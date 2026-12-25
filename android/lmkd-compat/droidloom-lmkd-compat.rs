//! Droidloom's low-memory killer for the Android cell.
//!
//! The activity manager keeps cached app processes for as long as lmkd lets
//! it and reports every process's importance (its oom_score_adj) to lmkd over
//! this socket. Stock lmkd cannot run in the cell (see lmkd-first-pixels.rc),
//! so this endpoint speaks the same protocol with a deliberately narrow
//! policy:
//!
//! * It kills only cached processes (oom_score_adj 900 and above), one at a
//!   time: the one Android ranks last first, and of equals the one cached for
//!   the longest time. The app somebody just left goes last. A visible app, a
//!   service, Android's own daemons and every process outside the cell's PID
//!   namespace stay out of reach.
//! * It kills only while less than 25 % of the host's memory is available. Full
//!   swap alone costs little: it is mostly pages nobody needs. With memory
//!   short it kills when free swap is below 10 %, checked whenever memory
//!   stalls (PSI "some", 70 ms per 1 s window, as stock lmkd) and every few
//!   seconds as the fallback without PSI, and on a complete stall (PSI "full",
//!   700 ms per 1 s window).
//! * A second complete stall within 10 s calls for a kill whatever is available:
//!   the host can stand still with memory left that it fails to reclaim.
//! * A kill uses a pidfd, then process_mrelease, and the activity manager
//!   learns of it (LMK_PROCKILL). A minimum interval, a per-minute budget and
//!   a back-off per UID keep apps that restart from being killed in a loop.
//! * It ranks the cell's processes for the host kernel's OOM killer: the
//!   supervisor mounts a writable process view for lmkd alone. Android's own
//!   processes (oom_score_adj below 0) keep the score the cell started with.
//!   Apps are ranked clearly above it, in Android's order, so that the host
//!   gives up every app before system_server, whose end restarts Android.
//!
//! Every decision is logged under the tag `lowmemorykiller`.
//! `persist.vendor.droidloom.lmkd.mode`, overridden by
//! `debug.droidloom.lmkd.mode`, selects `kill` (default), `dry-run` (decide
//! and log, kill nothing) or `off` (protocol and ranking only).

use std::collections::{HashMap, VecDeque};
use std::env;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

const CONTROL_SOCKET_ENV: &str = "ANDROID_SOCKET_lmkd";
const MAX_CONTROL_PACKET_BYTES: usize = 64;
const CONTROL_SOCKET_BACKLOG: libc::c_int = 8;
const MAX_CLIENTS: usize = 4;

// enum lmk_cmd, system/memory/lmkd/include/lmkd.h
const LMK_TARGET: u32 = 0;
const LMK_PROCPRIO: u32 = 1;
const LMK_PROCREMOVE: u32 = 2;
const LMK_PROCPURGE: u32 = 3;
const LMK_GETKILLCNT: u32 = 4;
const LMK_SUBSCRIBE: u32 = 5;
const LMK_PROCKILL: u32 = 6;
const LMK_UPDATE_PROPS: u32 = 7;
const LMK_START_MONITORING: u32 = 9;
const LMK_BOOT_COMPLETED: u32 = 10;
const LMK_PROCS_PRIO: u32 = 11;
const LMK_ASYNC_EVENT_KILL: u32 = 0;
const LMK_PROCPRIO_FIELDS: usize = 5;
const MAX_TARGETS: usize = 6;

const OOM_SCORE_ADJ_MIN: i32 = -1000;
const OOM_SCORE_ADJ_MAX: i32 = 1000;
/// ProcessList's CACHED_APP_MIN_ADJ: Android needs nothing scored below it.
const CACHED_APP_MIN_ADJ: i32 = 900;
/// How far the host score of the most important app is above the cell's own. A
/// process's size counts towards the host's choice as well, a thousandth of
/// memory and swap per point: system_server, the largest process that must
/// survive, stays below every app up to a tenth of both.
const APP_SCORE_MARGIN: i32 = 100;

const PSI_PATH: &str = "/proc/pressure/memory";
const MEMINFO_PATH: &str = "/proc/meminfo";
/// Where the supervisor mounts lmkd's writable `subset=pid` procfs.
const PROCESS_VIEW_PATH: &str = "/dev/droidloom-lmkd/proc";
const PSI_WINDOW_US: u32 = 1_000_000;
const PSI_SOME_STALL_US: u32 = 70_000;
const PSI_FULL_STALL_US: u32 = 700_000;
const LOW_SWAP_PERCENT: u64 = 10;
/// Below this share of the host's memory, memory counts as short.
const LOW_AVAILABLE_PERCENT: u64 = 25;
/// A complete stall this soon after another one is no passing hiccup.
const REPEATED_STALL: Duration = Duration::from_secs(10);
/// Below this the fallback check runs more often.
const NEAR_LOW_SWAP_PERCENT: u64 = 20;
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const NEAR_LOW_SWAP_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const KILL_INTERVAL: Duration = Duration::from_secs(2);
/// How long a kill may take before the next decision ignores it.
const KILL_WAIT: Duration = Duration::from_secs(1);
const KILLS_PER_MINUTE: usize = 12;
const UID_BACKOFF: Duration = Duration::from_secs(60);
const QUIET_LOG_INTERVAL: Duration = Duration::from_secs(60);
const STATUS_INTERVAL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcPrio {
    pid: i32,
    uid: u32,
    adj: i32,
    lmkd_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Request {
    Target(Vec<(i32, i32)>),
    ProcPrio(Vec<ProcPrio>),
    ProcRemove(i32),
    ProcPurge,
    GetKillCount { min_adj: i32, max_adj: i32 },
    Subscribe(u32),
    UpdateProps,
    StartMonitoring,
    BootCompleted,
}

fn words(packet: &[u8]) -> Option<Vec<i32>> {
    if packet.len() < 4 || packet.len() > MAX_CONTROL_PACKET_BYTES || packet.len() % 4 != 0 {
        return None;
    }
    Some(
        packet
            .chunks_exact(4)
            .map(|word| i32::from_be_bytes([word[0], word[1], word[2], word[3]]))
            .collect(),
    )
}

fn proc_prio(fields: &[i32]) -> ProcPrio {
    ProcPrio {
        pid: fields[0],
        uid: fields[1] as u32,
        adj: fields[2],
        // fields[3] is the process type, which this policy does not use.
        lmkd_only: fields.get(4).is_some_and(|value| *value != 0),
    }
}

/// Decodes one control packet; malformed or unknown packets yield `None`.
fn parse_request(packet: &[u8]) -> Option<Request> {
    let words = words(packet)?;
    let fields = &words[1..];
    match (words[0] as u32, fields.len()) {
        (LMK_TARGET, count) if count % 2 == 0 && count / 2 <= MAX_TARGETS => Some(Request::Target(
            fields
                .chunks_exact(2)
                .map(|pair| (pair[0], pair[1]))
                .collect(),
        )),
        (LMK_PROCPRIO, 3..=5) => Some(Request::ProcPrio(vec![proc_prio(fields)])),
        (LMK_PROCREMOVE, 1) => Some(Request::ProcRemove(fields[0])),
        (LMK_PROCPURGE, 0) => Some(Request::ProcPurge),
        (LMK_GETKILLCNT, 2) => Some(Request::GetKillCount {
            min_adj: fields[0],
            max_adj: fields[1],
        }),
        (LMK_SUBSCRIBE, 1) => Some(Request::Subscribe(fields[0] as u32)),
        (LMK_UPDATE_PROPS, 0) => Some(Request::UpdateProps),
        (LMK_START_MONITORING, 0) => Some(Request::StartMonitoring),
        (LMK_BOOT_COMPLETED, 0) => Some(Request::BootCompleted),
        (LMK_PROCS_PRIO, count) if count > 0 && count % LMK_PROCPRIO_FIELDS == 0 => {
            Some(Request::ProcPrio(
                fields
                    .chunks_exact(LMK_PROCPRIO_FIELDS)
                    .map(proc_prio)
                    .collect(),
            ))
        }
        _ => None,
    }
}

fn packet(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Kill,
    DryRun,
    Off,
}

impl Mode {
    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "kill" => Some(Self::Kill),
            "dry-run" => Some(Self::DryRun),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Kill => "kill",
            Self::DryRun => "dry-run",
            Self::Off => "off",
        }
    }
}

#[cfg(target_os = "android")]
fn property(name: &str) -> Option<String> {
    let name = CString::new(name).ok()?;
    let mut value = [0 as libc::c_char; libc::PROP_VALUE_MAX as usize];
    // SAFETY: a NUL-terminated name and a buffer of PROP_VALUE_MAX bytes, as
    // bionic requires; the value it writes is NUL-terminated.
    let length = unsafe { libc::__system_property_get(name.as_ptr(), value.as_mut_ptr()) };
    if length <= 0 {
        return None;
    }
    let bytes: Vec<u8> = value[..length as usize].iter().map(|c| *c as u8).collect();
    String::from_utf8(bytes).ok()
}

/// Host builds (tests) read the properties from the environment instead:
/// `debug.droidloom.lmkd.mode` becomes `DEBUG_DROIDLOOM_LMKD_MODE`.
#[cfg(not(target_os = "android"))]
fn property(name: &str) -> Option<String> {
    env::var(name.replace('.', "_").to_uppercase()).ok()
}

fn configured_mode() -> Mode {
    [
        "debug.droidloom.lmkd.mode",
        "persist.vendor.droidloom.lmkd.mode",
    ]
    .iter()
    .find_map(|name| property(name).and_then(|value| Mode::parse(&value)))
    .unwrap_or(Mode::Kill)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MemInfo {
    mem_total_kb: u64,
    mem_available_kb: u64,
    swap_total_kb: u64,
    swap_free_kb: u64,
}

impl MemInfo {
    fn parse(text: &str) -> Option<Self> {
        let mut info = Self::default();
        let mut seen = 0;
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(value) = value.parse::<u64>() else {
                continue;
            };
            let slot = match key {
                "MemTotal:" => &mut info.mem_total_kb,
                "MemAvailable:" => &mut info.mem_available_kb,
                "SwapTotal:" => &mut info.swap_total_kb,
                "SwapFree:" => &mut info.swap_free_kb,
                _ => continue,
            };
            *slot = value;
            seen += 1;
        }
        (seen == 4).then_some(info)
    }

    fn swap_free_percent(&self) -> Option<u64> {
        (self.swap_total_kb > 0).then(|| {
            self.swap_free_kb
                .min(self.swap_total_kb)
                .saturating_mul(100)
                / self.swap_total_kb
        })
    }

    fn swap_low(&self) -> bool {
        self.swap_total_kb > 0
            && self.swap_free_kb.saturating_mul(100)
                < self.swap_total_kb.saturating_mul(LOW_SWAP_PERCENT)
    }

    fn available_low(&self) -> bool {
        self.mem_available_kb.saturating_mul(100)
            < self.mem_total_kb.saturating_mul(LOW_AVAILABLE_PERCENT)
    }

    fn describe(&self) -> String {
        let available = format!(
            "{} of {} MB available",
            self.mem_available_kb / 1024,
            self.mem_total_kb / 1024
        );
        match self.swap_free_percent() {
            Some(percent) => format!(
                "swap {percent}% of {} MB free, {available}",
                self.swap_total_kb / 1024
            ),
            None => format!("no swap, {available}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    PsiSome,
    PsiFull,
    Check,
}

/// Why this moment calls for a kill, if it does. `stalled_before` is how long
/// ago the previous complete stall was.
fn kill_reason(
    trigger: Trigger,
    memory: &MemInfo,
    stalled_before: Option<Duration>,
) -> Option<String> {
    let short = memory.available_low();
    let why = match trigger {
        Trigger::PsiFull if short => format!(
            "complete memory stall (PSI full {} ms per {} ms)",
            PSI_FULL_STALL_US / 1000,
            PSI_WINDOW_US / 1000
        ),
        Trigger::PsiFull => {
            let before = stalled_before.filter(|before| *before <= REPEATED_STALL)?;
            format!(
                "second complete memory stall (PSI full) within {} ms",
                before.as_millis()
            )
        }
        Trigger::PsiSome if short && memory.swap_low() => {
            format!("memory stall (PSI some) and swap below {LOW_SWAP_PERCENT}%")
        }
        Trigger::Check if short && memory.swap_low() => {
            format!("swap below {LOW_SWAP_PERCENT}%")
        }
        Trigger::PsiSome | Trigger::Check => return None,
    };
    Some(format!("{why}, {}", memory.describe()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    pid: i32,
    uid: u32,
    adj: i32,
    /// How long Android has counted the process as cached.
    cached_for: Duration,
    rss_kb: u64,
    swap_kb: u64,
    name: String,
}

/// The cached process Android needs least whose UID was not killed just before.
/// Android's score rises with age, but the few cached processes a small device
/// keeps often share one score: then the one cached first goes first, and only
/// then the larger one.
fn choose_victim(candidates: &[Candidate], backed_off: impl Fn(u32) -> bool) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            candidate.adj >= CACHED_APP_MIN_ADJ
                && candidate.adj <= OOM_SCORE_ADJ_MAX
                && candidate.pid > 1
                && !backed_off(candidate.uid)
        })
        .max_by_key(|(_, candidate)| {
            (
                candidate.adj,
                candidate.cached_for,
                candidate.rss_kb.saturating_add(candidate.swap_kb),
            )
        })
        .map(|(index, _)| index)
}

/// The host OOM score for Android's score. Android's own processes keep the
/// cell's score, cached ones Android's, and the apps between them are spread
/// over the scores from [`APP_SCORE_MARGIN`] above the cell's, in their order.
fn host_score(adj: i32, floor: i32) -> i32 {
    let floor = floor.clamp(0, OOM_SCORE_ADJ_MAX);
    if adj < 0 {
        return floor;
    }
    let apps = (floor + APP_SCORE_MARGIN).min(OOM_SCORE_ADJ_MAX);
    if adj >= CACHED_APP_MIN_ADJ || apps >= CACHED_APP_MIN_ADJ {
        return adj.clamp(apps, OOM_SCORE_ADJ_MAX);
    }
    apps + adj * (CACHED_APP_MIN_ADJ - apps) / CACHED_APP_MIN_ADJ
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Status {
    tgid: Option<i32>,
    uid: Option<u32>,
    rss_kb: Option<u64>,
    swap_kb: Option<u64>,
    name: Option<String>,
}

impl Status {
    fn parse(text: &str) -> Self {
        let mut status = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let first = value.split_whitespace().next();
            match key {
                "Name" => status.name = Some(value.trim().to_owned()),
                "Tgid" => status.tgid = first.and_then(|v| v.parse().ok()),
                "Uid" => status.uid = first.and_then(|v| v.parse().ok()),
                "VmRSS" => status.rss_kb = first.and_then(|v| v.parse().ok()),
                "VmSwap" => status.swap_kb = first.and_then(|v| v.parse().ok()),
                _ => {}
            }
        }
        status
    }
}

fn read_status(pid: i32) -> io::Result<Status> {
    Ok(Status::parse(&fs::read_to_string(format!(
        "/proc/{pid}/status"
    ))?))
}

/// Android names its processes in argv[0]; the kernel's name is truncated.
fn process_name(pid: i32, status: &Status) -> String {
    fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .and_then(|bytes| {
            let first = bytes.split(|byte| *byte == 0).next()?.to_vec();
            String::from_utf8(first)
                .ok()
                .filter(|name| !name.is_empty())
        })
        .or_else(|| status.name.clone())
        .unwrap_or_else(|| "?".to_owned())
}

/// Host builds (tests) may point the kernel interfaces elsewhere; the cell's
/// binary always uses the real paths.
#[cfg(target_os = "android")]
fn env_path(_variable: &str, default: &str) -> String {
    default.to_owned()
}

#[cfg(not(target_os = "android"))]
fn env_path(variable: &str, default: &str) -> String {
    env::var(variable).unwrap_or_else(|_| default.to_owned())
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn cstring(text: &str) -> io::Result<CString> {
    CString::new(text).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn open(path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
    let path = cstring(path)?;
    // SAFETY: a NUL-terminated path; the descriptor is owned from here on.
    let fd = unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: a fresh descriptor returned by the kernel.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn write_all(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    // SAFETY: the buffer outlives the call.
    let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    if written < 0 {
        Err(last_error())
    } else if written as usize != bytes.len() {
        Err(io::Error::from(io::ErrorKind::WriteZero))
    } else {
        Ok(())
    }
}

/// One PSI trigger; it lives exactly as long as its descriptor.
struct PsiMonitor {
    fd: OwnedFd,
    description: String,
}

fn open_psi_monitor(path: &str, stall: &str, stall_us: u32) -> io::Result<PsiMonitor> {
    let mut last = io::Error::from(io::ErrorKind::InvalidInput);
    // Without CAP_SYS_RESOURCE the kernel accepts only whole 2 s windows; the
    // same fraction of a 2 s window is the closest equivalent.
    for factor in [1, 2] {
        let fd = open(path, libc::O_WRONLY)?;
        let window = PSI_WINDOW_US * factor;
        let trigger = format!("{stall} {} {window}\0", stall_us * factor);
        match write_all(fd.as_raw_fd(), trigger.as_bytes()) {
            Ok(()) => {
                return Ok(PsiMonitor {
                    fd,
                    description: format!(
                        "{stall} {} ms per {} ms",
                        stall_us * factor / 1000,
                        window / 1000
                    ),
                });
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// The microseconds in which every task stalled on memory at once, since boot.
fn full_stall_total(text: &str) -> Option<u64> {
    let line = text.lines().find(|line| line.starts_with("full "))?;
    line.rsplit_once("total=")?.1.trim().parse().ok()
}

/// Whether an event of the "full" trigger stands for a stall. A new trigger with
/// a 2 s window reports up to two that never happened (Linux 7.3).
fn stall_happened(before: Option<u64>, now: Option<u64>) -> bool {
    match (before, now) {
        (Some(before), Some(now)) => now.saturating_sub(before) >= u64::from(PSI_FULL_STALL_US) / 2,
        _ => true,
    }
}

/// Writes Android's process scores where the host's OOM killer reads them.
struct HostRanking {
    view: Option<OwnedFd>,
    floor: i32,
    written: HashMap<i32, i32>,
    failures: u64,
}

impl HostRanking {
    fn open(path: &str, floor: i32) -> (Self, String) {
        let ranking = |view| Self {
            view,
            floor,
            written: HashMap::new(),
            failures: 0,
        };
        let view = match open(path, libc::O_PATH | libc::O_DIRECTORY) {
            Ok(view) => view,
            Err(error) => {
                return (
                    ranking(None),
                    format!("host ranking unavailable ({path}: {error})"),
                );
            }
        };
        // SAFETY: zeroed statfs is a valid output buffer for fstatfs.
        let mut filesystem: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: a valid descriptor and output buffer.
        let result = unsafe { libc::fstatfs(view.as_raw_fd(), &mut filesystem) };
        if result != 0 || filesystem.f_type as i64 != 0x9fa0 {
            return (
                ranking(None),
                format!("host ranking unavailable ({path} is no procfs)"),
            );
        }
        (
            ranking(Some(view)),
            format!("host ranking via {path}, scores from {floor}"),
        )
    }

    /// The descriptor-relative write cannot reach anything outside the view.
    fn write(view: &OwnedFd, pid: i32, score: i32) -> io::Result<()> {
        let path = cstring(&format!("{pid}/oom_score_adj"))?;
        // SAFETY: a valid directory descriptor and a NUL-terminated relative path.
        let fd = unsafe {
            libc::openat(
                view.as_raw_fd(),
                path.as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(last_error());
        }
        // SAFETY: a fresh descriptor returned by the kernel.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        write_all(fd.as_raw_fd(), score.to_string().as_bytes())
    }

    /// Returns an error worth logging; vanished processes are not one.
    fn apply(&mut self, pid: i32, adj: i32) -> Option<String> {
        let view = self.view.as_ref()?;
        let score = host_score(adj, self.floor);
        if self.written.get(&pid) == Some(&score) {
            return None;
        }
        match Self::write(view, pid, score) {
            Ok(()) => {
                self.written.insert(pid, score);
                None
            }
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => None,
            Err(error) => {
                self.failures += 1;
                (self.failures <= 3 || self.failures % 1000 == 0).then(|| {
                    format!(
                        "cannot set oom_score_adj {score} for pid {pid}: {error} ({} failures)",
                        self.failures
                    )
                })
            }
        }
    }

    fn forget(&mut self, pid: i32) {
        self.written.remove(&pid);
    }
}

fn read_full_stall_total() -> Option<u64> {
    fs::read_to_string(env_path("DROIDLOOM_LMKD_PRESSURE", PSI_PATH))
        .ok()
        .and_then(|text| full_stall_total(&text))
}

/// Own oom_score_adj, inherited from the cell, as the floor for its processes.
fn inherited_score() -> i32 {
    fs::read_to_string("/proc/self/oom_score_adj")
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .unwrap_or(0)
        .clamp(0, OOM_SCORE_ADJ_MAX)
}

fn pidfd_open(pid: i32) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a PID and flags and returns a new descriptor.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: a fresh descriptor returned by the kernel.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Kills the process the pidfd pins after checking it is the registered one.
/// The pidfd keeps its PID from being reused until it is closed.
fn kill(victim: &Candidate) -> io::Result<(OwnedFd, Option<io::Error>)> {
    let pidfd = pidfd_open(victim.pid)?;
    let status = read_status(victim.pid)?;
    if status.tgid != Some(victim.pid) || status.uid != Some(victim.uid) {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "the PID now belongs to another process",
        ));
    }
    // SAFETY: a valid pidfd, a signal number and no siginfo.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if sent != 0 {
        return Err(last_error());
    }
    // Release the address space now instead of when the process gets to exit.
    // SAFETY: a valid pidfd of a process with a pending SIGKILL.
    let released = unsafe { libc::syscall(libc::SYS_process_mrelease, pidfd.as_raw_fd(), 0) };
    let release_error = (released != 0)
        .then(last_error)
        .filter(|error| error.raw_os_error() != Some(libc::ESRCH));
    Ok((pidfd, release_error))
}

const LOG_TAG: &str = "lowmemorykiller";
const ANDROID_LOG_INFO: u8 = 4;
const ANDROID_LOG_WARN: u8 = 5;
const ANDROID_LOG_ERROR: u8 = 6;

/// Android's log, written the way liblog does (logd's datagram socket), so
/// the program needs no library beyond the C library.
#[cfg(target_os = "android")]
struct Log {
    socket: Option<OwnedFd>,
}

#[cfg(target_os = "android")]
impl Log {
    fn new() -> Self {
        Self { socket: None }
    }

    fn connect() -> Option<OwnedFd> {
        // SAFETY: plain socket creation; the descriptor is owned below.
        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: a fresh descriptor returned by the kernel.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: zeroed sockaddr_un is valid; the path fits sun_path.
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (slot, byte) in address.sun_path.iter_mut().zip(b"/dev/socket/logdw") {
            *slot = *byte as libc::c_char;
        }
        // SAFETY: a valid socket and address of the stated size.
        let connected = unsafe {
            libc::connect(
                socket.as_raw_fd(),
                (&address as *const libc::sockaddr_un).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        (connected == 0).then_some(socket)
    }

    fn send(&mut self, priority: u8, message: &str) {
        if self.socket.is_none() {
            self.socket = Self::connect();
        }
        let Some(socket) = &self.socket else {
            return;
        };
        // SAFETY: zeroed timespec is a valid output buffer.
        let mut now: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: a valid clock and output buffer.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) };
        // android_log_header_t: log id (main), thread id, realtime seconds and
        // nanoseconds, packed in host byte order.
        let mut header = [0_u8; 11];
        // SAFETY: gettid has no preconditions.
        header[1..3].copy_from_slice(&(unsafe { libc::gettid() } as u16).to_ne_bytes());
        header[3..7].copy_from_slice(&(now.tv_sec as u32).to_ne_bytes());
        header[7..11].copy_from_slice(&(now.tv_nsec as u32).to_ne_bytes());
        let tag = format!("{LOG_TAG}\0");
        let text = format!("{message}\0");
        let parts: [&[u8]; 4] = [&header, &[priority], tag.as_bytes(), text.as_bytes()];
        let vectors = parts.map(|part| libc::iovec {
            iov_base: part.as_ptr() as *mut libc::c_void,
            iov_len: part.len(),
        });
        // SAFETY: four valid buffers that outlive the call.
        let sent = unsafe { libc::writev(socket.as_raw_fd(), vectors.as_ptr(), 4) };
        if sent < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN) {
            self.socket = None;
        }
    }
}

#[cfg(not(target_os = "android"))]
struct Log;

#[cfg(not(target_os = "android"))]
impl Log {
    fn new() -> Self {
        Self
    }

    fn send(&mut self, priority: u8, message: &str) {
        eprintln!("{LOG_TAG} {priority}: {message}");
    }
}

impl Log {
    fn info(&mut self, message: &str) {
        self.send(ANDROID_LOG_INFO, message);
    }

    fn warn(&mut self, message: &str) {
        self.send(ANDROID_LOG_WARN, message);
    }

    /// Kills, errors and status also reach the kernel log (stdio_to_kmsg),
    /// which outlives the cell's in-memory logcat on the host.
    fn notice(&mut self, priority: u8, message: &str) {
        self.send(priority, message);
        if cfg!(target_os = "android") {
            eprintln!("{LOG_TAG}: {message}");
        }
    }
}

struct Client {
    fd: OwnedFd,
    kill_events: bool,
}

struct Registered {
    uid: u32,
    adj: i32,
    /// When Android began to count it as cached; none while it does not.
    cached_since: Option<Instant>,
}

/// Since when a process with score `adj` is cached. A new score among the cached
/// ones only reflects that others came and went.
fn cached_since(adj: i32, before: Option<Instant>, now: Instant) -> Option<Instant> {
    (adj >= CACHED_APP_MIN_ADJ).then(|| before.unwrap_or(now))
}

struct Kill {
    pidfd: OwnedFd,
    pid: i32,
    at: Instant,
}

struct Lmkd {
    listener: OwnedFd,
    clients: Vec<Client>,
    processes: HashMap<i32, Registered>,
    ranking: HostRanking,
    psi: Vec<(PsiMonitor, Trigger)>,
    log: Log,
    booted: bool,
    pending: Option<Kill>,
    last_kill: Option<Instant>,
    last_full_stall: Option<Instant>,
    /// The host's counter of complete stalls at the last event, or at the start.
    full_stall_total: Option<u64>,
    recent_kills: VecDeque<Instant>,
    backed_off: HashMap<u32, Instant>,
    kills_by_adj: HashMap<i32, u32>,
    kill_count: u64,
    next_check: Instant,
    next_status: Instant,
    quiet_until: HashMap<&'static str, Instant>,
    mode: Mode,
}

fn inherited_listener() -> Result<OwnedFd, String> {
    let raw_fd = env::var(CONTROL_SOCKET_ENV)
        .map_err(|_| format!("missing {CONTROL_SOCKET_ENV}"))?
        .parse::<RawFd>()
        .map_err(|error| format!("invalid {CONTROL_SOCKET_ENV}: {error}"))?;
    if raw_fd < 0 {
        return Err(format!("invalid negative {CONTROL_SOCKET_ENV}"));
    }
    // Android init creates and binds service sockets but leaves listen(2) to
    // the daemon.
    // SAFETY: plain syscalls on the inherited descriptor.
    if unsafe { libc::listen(raw_fd, CONTROL_SOCKET_BACKLOG) } != 0 {
        return Err(format!("listen on {CONTROL_SOCKET_ENV}: {}", last_error()));
    }
    // SAFETY: as above.
    let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(format!(
            "make {CONTROL_SOCKET_ENV} non-blocking: {}",
            last_error()
        ));
    }
    // Android init created, bound, and exclusively transferred this descriptor
    // to the service. FromRawFd establishes the single Rust owner.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

fn send_packet(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    // SAFETY: the buffer outlives the call.
    let sent = unsafe {
        libc::send(
            fd,
            bytes.as_ptr().cast(),
            bytes.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        )
    };
    if sent < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

impl Lmkd {
    fn new(listener: OwnedFd) -> Self {
        let now = Instant::now();
        let mut log = Log::new();
        let floor = inherited_score();
        let (ranking, ranking_note) = HostRanking::open(
            &env_path("DROIDLOOM_LMKD_PROCESS_VIEW", PROCESS_VIEW_PATH),
            floor,
        );
        let psi_path = env_path("DROIDLOOM_LMKD_PRESSURE", PSI_PATH);
        let mut psi = Vec::new();
        let mut psi_notes = Vec::new();
        for (stall, threshold, trigger) in [
            ("some", PSI_SOME_STALL_US, Trigger::PsiSome),
            ("full", PSI_FULL_STALL_US, Trigger::PsiFull),
        ] {
            match open_psi_monitor(&psi_path, stall, threshold) {
                Ok(monitor) => {
                    psi_notes.push(monitor.description.clone());
                    psi.push((monitor, trigger));
                }
                Err(error) => psi_notes.push(format!("no PSI {stall} trigger ({error})")),
            }
        }
        let mode = configured_mode();
        log.notice(
            ANDROID_LOG_INFO,
            &format!(
                "started: mode {}, {}, swap check every {} s, {}; kills only oom_score_adj >= {CACHED_APP_MIN_ADJ}",
                mode.name(),
                psi_notes.join(", "),
                CHECK_INTERVAL.as_secs(),
                ranking_note
            ),
        );
        Self {
            listener,
            clients: Vec::new(),
            processes: HashMap::new(),
            ranking,
            psi,
            log,
            booted: false,
            pending: None,
            last_kill: None,
            last_full_stall: None,
            full_stall_total: read_full_stall_total(),
            recent_kills: VecDeque::new(),
            backed_off: HashMap::new(),
            kills_by_adj: HashMap::new(),
            kill_count: 0,
            next_check: now + CHECK_INTERVAL,
            next_status: now + STATUS_INTERVAL,
            quiet_until: HashMap::new(),
            mode,
        }
    }

    /// Logs repeated non-events at most once per QUIET_LOG_INTERVAL each.
    fn quiet(&mut self, key: &'static str, now: Instant, message: &str) {
        if self.quiet_until.get(key).is_some_and(|until| now < *until) {
            return;
        }
        self.quiet_until.insert(key, now + QUIET_LOG_INTERVAL);
        self.log.info(message);
    }

    fn booted(&self) -> bool {
        self.booted || property("sys.boot_completed").as_deref() == Some("1")
    }

    fn register(&mut self, request: ProcPrio) {
        if request.pid <= 0 || !(OOM_SCORE_ADJ_MIN..=OOM_SCORE_ADJ_MAX).contains(&request.adj) {
            self.log.warn(&format!(
                "ignoring invalid registration of pid {} with oom_score_adj {}",
                request.pid, request.adj
            ));
            return;
        }
        if !self.processes.contains_key(&request.pid) {
            // As stock lmkd: only thread group leaders, and only live ones.
            match read_status(request.pid) {
                Ok(status) if status.tgid == Some(request.pid) => {}
                Ok(_) => {
                    self.log.warn(&format!(
                        "ignoring registration of pid {}: not a thread group leader",
                        request.pid
                    ));
                    return;
                }
                Err(_) => return,
            }
        }
        let before = self
            .processes
            .get(&request.pid)
            .and_then(|process| process.cached_since);
        self.processes.insert(
            request.pid,
            Registered {
                uid: request.uid,
                adj: request.adj,
                cached_since: cached_since(request.adj, before, Instant::now()),
            },
        );
        if !request.lmkd_only {
            if let Some(error) = self.ranking.apply(request.pid, request.adj) {
                self.log.warn(&error);
            }
        }
    }

    fn unregister(&mut self, pid: i32) {
        self.processes.remove(&pid);
        self.ranking.forget(pid);
    }

    fn handle(&mut self, client: usize, request: Request) {
        let reply = match request {
            Request::Target(levels) => {
                let levels: Vec<String> = levels
                    .iter()
                    .map(|(pages, adj)| format!("{adj}:{pages}"))
                    .collect();
                self.quiet(
                    "target",
                    Instant::now(),
                    &format!(
                        "activity manager levels (adj:pages) {} noted, unused by this policy",
                        levels.join(" ")
                    ),
                );
                None
            }
            Request::ProcPrio(processes) => {
                for process in processes {
                    self.register(process);
                }
                None
            }
            Request::ProcRemove(pid) => {
                self.unregister(pid);
                None
            }
            Request::ProcPurge => {
                self.processes.clear();
                self.ranking.written.clear();
                None
            }
            Request::GetKillCount { min_adj, max_adj } => {
                let count: u32 = self
                    .kills_by_adj
                    .iter()
                    .filter(|(adj, _)| (min_adj..=max_adj).contains(adj))
                    .map(|(_, count)| *count)
                    .sum();
                Some(packet(&[LMK_GETKILLCNT, count]))
            }
            Request::Subscribe(event) => {
                if event == LMK_ASYNC_EVENT_KILL {
                    self.clients[client].kill_events = true;
                }
                None
            }
            Request::UpdateProps => {
                self.update_mode();
                Some(packet(&[LMK_UPDATE_PROPS, 0]))
            }
            Request::StartMonitoring => {
                self.booted = true;
                None
            }
            Request::BootCompleted => {
                self.booted = true;
                Some(packet(&[LMK_BOOT_COMPLETED, 0]))
            }
        };
        if let Some(reply) = reply {
            let _ = send_packet(self.clients[client].fd.as_raw_fd(), &reply);
        }
    }

    fn update_mode(&mut self) {
        let mode = configured_mode();
        if mode != self.mode {
            self.log.notice(
                ANDROID_LOG_INFO,
                &format!("mode {} -> {}", self.mode.name(), mode.name()),
            );
            self.mode = mode;
        }
    }

    fn accept(&mut self) {
        loop {
            // SAFETY: accept4 on the listening socket; no peer address wanted.
            let fd = unsafe {
                libc::accept4(
                    self.listener.as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                )
            };
            if fd < 0 {
                return;
            }
            // SAFETY: a fresh descriptor returned by the kernel.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if self.clients.len() >= MAX_CLIENTS {
                self.log
                    .warn("refusing a control connection: too many clients");
                continue;
            }
            self.clients.push(Client {
                fd,
                kill_events: false,
            });
        }
    }

    /// Reads every queued packet; false once the client has gone.
    fn serve(&mut self, client: usize) -> bool {
        let mut buffer = [0_u8; MAX_CONTROL_PACKET_BYTES + 4];
        loop {
            // SAFETY: a valid descriptor and buffer; MSG_TRUNC reports the
            // full length of an oversized packet.
            let length = unsafe {
                libc::recv(
                    self.clients[client].fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    libc::MSG_DONTWAIT | libc::MSG_TRUNC,
                )
            };
            if length == 0 {
                return false;
            }
            if length < 0 {
                return matches!(
                    last_error().raw_os_error(),
                    Some(libc::EAGAIN | libc::EINTR)
                );
            }
            let length = length as usize;
            match (length <= MAX_CONTROL_PACKET_BYTES)
                .then(|| parse_request(&buffer[..length]))
                .flatten()
            {
                Some(request) => self.handle(client, request),
                None => self.quiet(
                    "malformed",
                    Instant::now(),
                    &format!("ignoring a malformed or unknown control packet of {length} bytes"),
                ),
            }
        }
    }

    fn candidates(&mut self) -> Vec<Candidate> {
        let now = Instant::now();
        let cached: Vec<(i32, u32, i32, Duration)> = self
            .processes
            .iter()
            .filter_map(|(pid, process)| {
                let since = process.cached_since?;
                let cached_for = now.saturating_duration_since(since);
                Some((*pid, process.uid, process.adj, cached_for))
            })
            .collect();
        let mut candidates = Vec::new();
        for (pid, uid, adj, cached_for) in cached {
            match read_status(pid) {
                Ok(status) if status.tgid == Some(pid) && status.uid == Some(uid) => {
                    // Kernel threads and zombies have no VmRSS.
                    let Some(rss_kb) = status.rss_kb else {
                        continue;
                    };
                    candidates.push(Candidate {
                        pid,
                        uid,
                        adj,
                        cached_for,
                        rss_kb,
                        swap_kb: status.swap_kb.unwrap_or(0),
                        name: process_name(pid, &status),
                    });
                }
                // Gone or reused without the activity manager telling us yet.
                _ => self.unregister(pid),
            }
        }
        candidates
    }

    fn evaluate(&mut self, trigger: Trigger, now: Instant) {
        let mut stalled_before = None;
        if trigger == Trigger::PsiFull {
            let total = read_full_stall_total();
            let before = std::mem::replace(&mut self.full_stall_total, total);
            if !stall_happened(before, total) {
                return;
            }
            stalled_before = self
                .last_full_stall
                .replace(now)
                .map(|at| now.saturating_duration_since(at));
        }
        self.update_mode();
        if self.mode == Mode::Off {
            return;
        }
        let memory = match fs::read_to_string(env_path("DROIDLOOM_LMKD_MEMINFO", MEMINFO_PATH))
            .ok()
            .and_then(|text| MemInfo::parse(&text))
        {
            Some(memory) => memory,
            None => {
                self.quiet("meminfo", now, "cannot read /proc/meminfo; no decision");
                return;
            }
        };
        let near_low = memory
            .swap_free_percent()
            .is_some_and(|percent| percent < NEAR_LOW_SWAP_PERCENT);
        self.next_check = now
            + if near_low {
                NEAR_LOW_SWAP_CHECK_INTERVAL
            } else {
                CHECK_INTERVAL
            };
        let Some(reason) = kill_reason(trigger, &memory, stalled_before) else {
            // Swap that is merely full is not worth a line every few seconds,
            // but which stalls were let pass is.
            if trigger == Trigger::PsiFull {
                let message = format!(
                    "complete memory stall with memory left, no kill unless it repeats within {} s: {}",
                    REPEATED_STALL.as_secs(),
                    memory.describe()
                );
                self.quiet("stall", now, &message);
            } else if memory.swap_low() {
                let message = format!("swap is low but memory is not: {}", memory.describe());
                self.quiet("swap", now, &message);
            }
            return;
        };
        if !self.booted() {
            self.quiet(
                "boot",
                now,
                &format!("not killing before boot completed: {reason}"),
            );
            return;
        }
        if self.pending.is_some()
            || self
                .last_kill
                .is_some_and(|last| now.duration_since(last) < KILL_INTERVAL)
        {
            return;
        }
        while self
            .recent_kills
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            self.recent_kills.pop_front();
        }
        if self.recent_kills.len() >= KILLS_PER_MINUTE {
            self.quiet(
                "budget",
                now,
                &format!("kill budget of {KILLS_PER_MINUTE} per minute spent; waiting: {reason}"),
            );
            return;
        }
        self.backed_off
            .retain(|_, at| now.duration_since(*at) < UID_BACKOFF);
        let candidates = self.candidates();
        let backed_off = &self.backed_off;
        let Some(index) = choose_victim(&candidates, |uid| backed_off.contains_key(&uid)) else {
            let message = format!(
                "no cached process to kill ({} cached, {} backed off): {reason}",
                candidates.len(),
                candidates
                    .iter()
                    .filter(|candidate| self.backed_off.contains_key(&candidate.uid))
                    .count()
            );
            self.quiet("nothing", now, &message);
            return;
        };
        let victim = candidates[index].clone();
        let summary = format!(
            "'{}' ({}), uid {}, oom_score_adj {} to free {}kB rss, {}kB swap, cached for {} s; reason: {reason}",
            victim.name,
            victim.pid,
            victim.uid,
            victim.adj,
            victim.rss_kb,
            victim.swap_kb,
            victim.cached_for.as_secs()
        );
        self.last_kill = Some(now);
        self.recent_kills.push_back(now);
        self.backed_off.insert(victim.uid, now);
        if self.mode == Mode::DryRun {
            self.log
                .notice(ANDROID_LOG_INFO, &format!("dry run, would kill {summary}"));
            return;
        }
        match kill(&victim) {
            Ok((pidfd, release_error)) => {
                self.kill_count += 1;
                *self.kills_by_adj.entry(victim.adj).or_insert(0) += 1;
                self.log
                    .notice(ANDROID_LOG_INFO, &format!("Kill {summary}"));
                if let Some(error) = release_error {
                    self.log
                        .warn(&format!("process_mrelease of pid {}: {error}", victim.pid));
                }
                self.unregister(victim.pid);
                self.pending = Some(Kill {
                    pidfd,
                    pid: victim.pid,
                    at: now,
                });
                let notice = packet(&[
                    LMK_PROCKILL,
                    victim.pid as u32,
                    victim.uid,
                    victim.rss_kb.min(u64::from(u32::MAX)) as u32,
                ]);
                for client in self.clients.iter().filter(|client| client.kill_events) {
                    let _ = send_packet(client.fd.as_raw_fd(), &notice);
                }
            }
            Err(error) => {
                self.log.notice(
                    ANDROID_LOG_ERROR,
                    &format!("failed to kill pid {}: {error}", victim.pid),
                );
                self.unregister(victim.pid);
            }
        }
    }

    fn status(&mut self, now: Instant) {
        self.next_status = now + STATUS_INTERVAL;
        let cached = self
            .processes
            .values()
            .filter(|process| process.adj >= CACHED_APP_MIN_ADJ)
            .count();
        let memory = fs::read_to_string(env_path("DROIDLOOM_LMKD_MEMINFO", MEMINFO_PATH))
            .ok()
            .and_then(|text| MemInfo::parse(&text))
            .map_or_else(|| "memory unknown".to_owned(), |memory| memory.describe());
        let message = format!(
            "status: mode {}, {} processes ({} cached), {} kills, {} ranking failures, {}",
            self.mode.name(),
            self.processes.len(),
            cached,
            self.kill_count,
            self.ranking.failures,
            memory
        );
        self.log.notice(ANDROID_LOG_INFO, &message);
    }

    fn timeout(&self, now: Instant) -> libc::c_int {
        let mut deadline = self.next_check.min(self.next_status);
        if let Some(pending) = &self.pending {
            deadline = deadline.min(pending.at + KILL_WAIT);
        }
        let wait = deadline.saturating_duration_since(now);
        wait.as_millis().clamp(1, 60_000) as libc::c_int
    }

    fn run(&mut self) -> ! {
        loop {
            let now = Instant::now();
            let mut fds = vec![libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            for (monitor, _) in &self.psi {
                fds.push(libc::pollfd {
                    fd: monitor.fd.as_raw_fd(),
                    events: libc::POLLPRI,
                    revents: 0,
                });
            }
            let pending_slot = self.pending.as_ref().map(|pending| {
                fds.push(libc::pollfd {
                    fd: pending.pidfd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                fds.len() - 1
            });
            let first_client = fds.len();
            for client in &self.clients {
                fds.push(libc::pollfd {
                    fd: client.fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            // SAFETY: a valid array of pollfd entries.
            let ready = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as libc::nfds_t,
                    self.timeout(now),
                )
            };
            if ready < 0 {
                if last_error().raw_os_error() != Some(libc::EINTR) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
            let now = Instant::now();
            if let Some(slot) = pending_slot {
                if let Some(pending) = &self.pending {
                    if fds[slot].revents != 0 {
                        let message = format!(
                            "pid {} gone {} ms after the kill",
                            pending.pid,
                            now.duration_since(pending.at).as_millis()
                        );
                        self.log.info(&message);
                        self.pending = None;
                    } else if now.duration_since(pending.at) >= KILL_WAIT {
                        let message = format!(
                            "pid {} still exiting after {} ms",
                            pending.pid,
                            KILL_WAIT.as_millis()
                        );
                        self.log.warn(&message);
                        self.pending = None;
                    }
                }
            }
            let mut triggers = Vec::new();
            let mut broken = Vec::new();
            for (index, (_, trigger)) in self.psi.iter().enumerate() {
                let revents = fds[1 + index].revents;
                if revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                    broken.push(index);
                } else if revents & libc::POLLPRI != 0 {
                    triggers.push(*trigger);
                }
            }
            for index in broken.into_iter().rev() {
                let (monitor, _) = self.psi.remove(index);
                self.log.notice(
                    ANDROID_LOG_WARN,
                    &format!(
                        "PSI trigger {} failed; continuing with the swap check",
                        monitor.description
                    ),
                );
            }
            // The stronger trigger decides when both fire.
            triggers.sort_by_key(|trigger| *trigger != Trigger::PsiFull);
            if let Some(trigger) = triggers.first() {
                self.evaluate(*trigger, now);
            }
            if now >= self.next_check {
                self.evaluate(Trigger::Check, now);
                if now >= self.next_check {
                    self.next_check = now + CHECK_INTERVAL;
                }
            }
            if now >= self.next_status {
                self.status(now);
            }
            let mut gone = Vec::new();
            for (offset, entry) in fds[first_client..].iter().enumerate() {
                if entry.revents == 0 {
                    continue;
                }
                if entry.revents & libc::POLLIN != 0 && self.serve(offset) {
                    continue;
                }
                if entry.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)
                    != 0
                {
                    gone.push(offset);
                }
            }
            for offset in gone.into_iter().rev() {
                self.clients.remove(offset);
            }
            if fds[0].revents & libc::POLLIN != 0 {
                self.accept();
            }
        }
    }
}

fn main() {
    // A client can disappear between a request and its reply; sends use
    // MSG_NOSIGNAL, and nothing else may die of SIGPIPE either.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let listener = inherited_listener().unwrap_or_else(|error| panic!("LMKD socket: {error}"));
    Lmkd::new(listener).run()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(values: &[i32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_be_bytes())
            .collect()
    }

    fn candidate(pid: i32, uid: u32, adj: i32, rss_kb: u64, swap_kb: u64) -> Candidate {
        Candidate {
            pid,
            uid,
            adj,
            cached_for: Duration::ZERO,
            rss_kb,
            swap_kb,
            name: format!("p{pid}"),
        }
    }

    #[test]
    fn decodes_the_activity_managers_packets() {
        assert_eq!(
            parse_request(&request(&[1, 4242, 10123, 905, 0, 0])),
            Some(Request::ProcPrio(vec![ProcPrio {
                pid: 4242,
                uid: 10123,
                adj: 905,
                lmkd_only: false
            }]))
        );
        assert_eq!(
            parse_request(&request(&[1, 7, 1000, -900])),
            Some(Request::ProcPrio(vec![ProcPrio {
                pid: 7,
                uid: 1000,
                adj: -900,
                lmkd_only: false
            }]))
        );
        assert_eq!(
            parse_request(&request(&[11, 1, 2, 900, 0, 0, 3, 4, 999, 0, 1])),
            Some(Request::ProcPrio(vec![
                ProcPrio {
                    pid: 1,
                    uid: 2,
                    adj: 900,
                    lmkd_only: false
                },
                ProcPrio {
                    pid: 3,
                    uid: 4,
                    adj: 999,
                    lmkd_only: true
                }
            ]))
        );
        assert_eq!(
            parse_request(&request(&[2, 4242])),
            Some(Request::ProcRemove(4242))
        );
        assert_eq!(parse_request(&request(&[3])), Some(Request::ProcPurge));
        assert_eq!(
            parse_request(&request(&[4, 900, 1000])),
            Some(Request::GetKillCount {
                min_adj: 900,
                max_adj: 1000
            })
        );
        assert_eq!(
            parse_request(&request(&[5, 0])),
            Some(Request::Subscribe(0))
        );
        assert_eq!(
            parse_request(&request(&[0, 18432, 0, 23040, 100, 27648, 200])),
            Some(Request::Target(vec![
                (18432, 0),
                (23040, 100),
                (27648, 200)
            ]))
        );
        assert_eq!(parse_request(&request(&[7])), Some(Request::UpdateProps));
        assert_eq!(
            parse_request(&request(&[9])),
            Some(Request::StartMonitoring)
        );
        assert_eq!(parse_request(&request(&[10])), Some(Request::BootCompleted));
    }

    #[test]
    fn rejects_malformed_and_outgoing_packets() {
        assert_eq!(parse_request(&[0, 0, 0]), None);
        assert_eq!(parse_request(&[0; MAX_CONTROL_PACKET_BYTES + 4]), None);
        assert_eq!(parse_request(&request(&[1, 2, 3])), None);
        assert_eq!(parse_request(&request(&[1, 2, 3, 4, 5, 6, 7])), None);
        assert_eq!(parse_request(&request(&[11, 1, 2, 3, 4])), None);
        assert_eq!(parse_request(&request(&[6, 1, 2, 3])), None);
        assert_eq!(parse_request(&request(&[0, 1, 2, 3])), None);
        assert_eq!(parse_request(&request(&[42])), None);
    }

    #[test]
    fn synchronous_replies_have_the_stock_shape() {
        assert_eq!(packet(&[LMK_GETKILLCNT, 3]), request(&[4, 3]));
        assert_eq!(packet(&[LMK_UPDATE_PROPS, 0]), request(&[7, 0]));
        assert_eq!(packet(&[LMK_BOOT_COMPLETED, 0]), request(&[10, 0]));
        // ProcessList accepts LMK_PROCKILL only with exactly 16 bytes.
        assert_eq!(packet(&[LMK_PROCKILL, 1, 2, 3]).len(), 16);
    }

    #[test]
    fn reads_swap_from_meminfo() {
        let text = "MemTotal:        3614004 kB\nMemFree:          191000 kB\n\
                    MemAvailable:     858000 kB\nSwapTotal:       1807000 kB\n\
                    SwapFree:            236 kB\n";
        let memory = MemInfo::parse(text).unwrap();
        assert_eq!(memory.mem_total_kb, 3_614_004);
        assert_eq!(memory.swap_free_kb, 236);
        assert_eq!(memory.swap_free_percent(), Some(0));
        assert!(memory.swap_low());
        assert!(memory.available_low());
        assert_eq!(MemInfo::parse("MemTotal: 1 kB\n"), None);
        let roomy = MemInfo {
            mem_total_kb: 1000,
            mem_available_kb: 250,
            swap_total_kb: 1000,
            swap_free_kb: 100,
        };
        assert!(!roomy.swap_low());
        assert!(!roomy.available_low());
        assert!(MemInfo {
            mem_available_kb: 249,
            ..roomy
        }
        .available_low());
        assert!(MemInfo {
            swap_free_kb: 99,
            ..roomy
        }
        .swap_low());
        let no_swap = MemInfo {
            swap_total_kb: 0,
            swap_free_kb: 0,
            ..roomy
        };
        assert!(!no_swap.swap_low());
        assert_eq!(no_swap.swap_free_percent(), None);
    }

    /// opal: 3.5 GB of memory, 1.7 GB of zram.
    fn opal(available_mb: u64, swap_free_percent: u64) -> MemInfo {
        MemInfo {
            mem_total_kb: 3_614_004,
            mem_available_kb: available_mb * 1024,
            swap_total_kb: 1_807_000,
            swap_free_kb: 1_807_000 * swap_free_percent / 100,
        }
    }

    #[test]
    fn kills_only_while_memory_is_short() {
        let kills = |trigger, memory: MemInfo| kill_reason(trigger, &memory, None).is_some();
        // 882 MB are 25 % there. Full swap with 934 to 1719 MB available, as
        // after every start of the phone, kills nothing.
        for available in [934, 1238, 1463, 1719] {
            for trigger in [Trigger::Check, Trigger::PsiSome, Trigger::PsiFull] {
                assert!(!kills(trigger, opal(available, 0)));
            }
        }
        assert!(kills(Trigger::Check, opal(746, 9)));
        assert!(kills(Trigger::PsiSome, opal(746, 9)));
        // Short memory with swap left is what swap is for.
        assert!(!kills(Trigger::Check, opal(746, 40)));
        assert!(!kills(Trigger::PsiSome, opal(746, 40)));
        assert!(kills(Trigger::PsiFull, opal(746, 40)));
    }

    #[test]
    fn a_second_complete_stall_kills_with_memory_left() {
        let after = |seconds| {
            kill_reason(
                Trigger::PsiFull,
                &opal(1502, 60),
                Some(Duration::from_secs(seconds)),
            )
        };
        assert!(after(1).unwrap().contains("within 1000 ms"));
        assert!(after(10).is_some());
        assert_eq!(after(11), None);
        // Only complete stalls count.
        for trigger in [Trigger::Check, Trigger::PsiSome] {
            assert_eq!(
                kill_reason(trigger, &opal(1502, 0), Some(Duration::from_secs(1))),
                None
            );
        }
    }

    #[test]
    fn a_stall_that_never_happened_is_no_stall() {
        let pressure = "some avg10=0.00 avg60=0.10 avg300=0.02 total=936637211\n\
                        full avg10=0.00 avg60=0.09 avg300=0.01 total=911353935\n";
        assert_eq!(full_stall_total(pressure), Some(911_353_935));
        assert_eq!(full_stall_total("some avg10=0.00 total=1\n"), None);
        assert!(!stall_happened(Some(1000), Some(1622)));
        assert!(stall_happened(Some(1000), Some(701_000)));
        // Without the counter the kernel's word counts.
        assert!(stall_happened(None, Some(5)));
        assert!(stall_happened(Some(5), None));
    }

    #[test]
    fn chooses_the_oldest_cached_process_only() {
        let candidates = [
            candidate(10, 10010, 0, 900_000, 0),
            candidate(11, 10011, 899, 800_000, 0),
            candidate(12, 10012, 900, 40_000, 10_000),
            candidate(13, 10013, 999, 3_000, 3_000),
            candidate(14, 10014, 950, 10_000, 0),
            candidate(1, 0, 999, 900_000, 0),
        ];
        assert_eq!(choose_victim(&candidates, |_| false), Some(3));
        assert_eq!(choose_victim(&candidates, |uid| uid == 10013), Some(4));
        assert_eq!(
            choose_victim(&candidates, |uid| uid == 10013 || uid == 10014),
            Some(2)
        );
        assert_eq!(choose_victim(&candidates[..2], |_| false), None);
    }

    #[test]
    fn of_equal_scores_the_first_cached_goes_first() {
        let cached = |pid, adj, seconds, rss_kb| Candidate {
            cached_for: Duration::from_secs(seconds),
            ..candidate(pid, 10_000 + pid as u32, adj, rss_kb, 0)
        };
        // The browser somebody just left is the largest and goes last.
        let equal = [
            cached(20, 905, 3, 236_000),
            cached(21, 905, 600, 113_000),
            cached(22, 905, 90, 123_000),
        ];
        assert_eq!(choose_victim(&equal, |_| false), Some(1));
        assert_eq!(choose_victim(&equal, |uid| uid == 10_021), Some(2));
        assert_eq!(
            choose_victim(&equal, |uid| uid == 10_021 || uid == 10_022),
            Some(0)
        );
        // 24 December, 13:21, on the phone: Nextcloud (905) went first and
        // Aurora (995), Gallery (955) and VLC (999) after it.
        let phone = [
            cached(30, 905, 30, 190_000),
            cached(31, 999, 500, 60_000),
            cached(32, 995, 480, 80_000),
            cached(33, 955, 450, 70_000),
        ];
        assert_eq!(choose_victim(&phone, |_| false), Some(1));
        // Cached at the same moment, the larger one.
        let tie = [cached(40, 905, 5, 10), cached(41, 905, 5, 20)];
        assert_eq!(choose_victim(&tie, |_| false), Some(1));
    }

    #[test]
    fn a_process_stays_cached_until_android_needs_it() {
        let start = Instant::now();
        let later = start + Duration::from_secs(5);
        let first = cached_since(905, None, start);
        assert_eq!(first, Some(start));
        assert_eq!(cached_since(915, first, later), Some(start));
        assert_eq!(cached_since(0, first, later), None);
        assert_eq!(cached_since(905, None, later), Some(later));
    }

    #[test]
    fn the_host_gives_up_every_app_before_android_itself() {
        // system_server, persistent apps and native daemons.
        for adj in [-1000, -900, -800, -700, -1] {
            assert_eq!(host_score(adj, 300), 300);
            assert_eq!(host_score(adj, 0), 0);
        }
        assert_eq!(host_score(0, 300), 400);
        assert_eq!(host_score(0, 0), 100);
        // Cached processes keep Android's score.
        assert_eq!(host_score(905, 300), 905);
        assert_eq!(host_score(1000, 300), 1000);
        assert_eq!(host_score(5000, -500), 1000);
        // The order never changes, whatever the cell started with.
        for floor in [-500, 0, 300, 799, 850, 1000] {
            let scores: Vec<i32> = (-1000..=1000).map(|adj| host_score(adj, floor)).collect();
            assert!(scores.windows(2).all(|pair| pair[0] <= pair[1]), "{floor}");
            assert!(scores
                .iter()
                .all(|score| (floor.max(0)..=1000).contains(score)));
        }
        // opal: points for size (kB) and score, as the kernel counts them.
        let total_kb = 3_614_004 + 1_807_000;
        let points = |adj: i32, size_kb: i32| size_kb + host_score(adj, 300) * (total_kb / 1000);
        let system_server = points(-900, 310_000);
        for (adj, size_kb) in [(0, 60_000), (100, 110_000), (200, 100_000), (905, 100_000)] {
            assert!(points(adj, size_kb) > system_server, "{adj}");
        }
    }

    #[test]
    fn modes_parse_and_default_to_kill() {
        assert_eq!(Mode::parse("kill"), Some(Mode::Kill));
        assert_eq!(Mode::parse(" dry-run\n"), Some(Mode::DryRun));
        assert_eq!(Mode::parse("off"), Some(Mode::Off));
        assert_eq!(Mode::parse("on"), None);
    }

    #[test]
    fn reads_process_status() {
        let status = Status::parse(
            "Name:\tcom.example\nTgid:\t4242\nPid:\t4242\nUid:\t10123\t10123\t10123\t10123\n\
             VmRSS:\t   45000 kB\nVmSwap:\t   12000 kB\n",
        );
        assert_eq!(status.tgid, Some(4242));
        assert_eq!(status.uid, Some(10123));
        assert_eq!(status.rss_kb, Some(45000));
        assert_eq!(status.swap_kb, Some(12000));
        assert_eq!(status.name.as_deref(), Some("com.example"));
        assert_eq!(Status::parse("Tgid:\t2\n").rss_kb, None);
    }

    /// The real kernel path on an own child: pidfd, SIGKILL, process_mrelease.
    #[test]
    fn kills_a_verified_process_through_its_pidfd() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let status = read_status(pid).unwrap();
        let victim = candidate(pid, status.uid.unwrap(), 950, 1, 0);
        assert!(kill(&Candidate {
            uid: victim.uid + 1,
            ..victim.clone()
        })
        .is_err());
        let (_pidfd, _release) = kill(&victim).unwrap();
        let exit = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(exit.signal(), Some(libc::SIGKILL));
    }

    /// Raising an own child's score needs no privilege.
    #[test]
    fn ranks_processes_through_a_procfs_view() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let (mut ranking, note) = HostRanking::open("/proc", inherited_score());
        assert!(note.starts_with("host ranking via /proc"), "{note}");
        assert_eq!(ranking.apply(pid, 977), None);
        let score = fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap();
        assert_eq!(score.trim(), "977");
        assert_eq!(ranking.written.get(&pid), Some(&977));
        let (missing, note) = HostRanking::open("/nonexistent-droidloom-view", 0);
        assert!(missing.view.is_none(), "{note}");
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
