//! Crash reports (feature `crash`). A panic hook and a fatal-signal handler write one JSON file to `<dir>/crashes/`; nothing is
//! sent from the crashing process. On the next launch the app either asks the user (`pending_crashes`,
//! `send_crash`, `discard_crash`; no install id is sent) or sends them all (`send_all_crashes`).
//! With the `gpui` and `feedback` features, `ui::ask_crash` is the ready ask window.

use crate::{Client, Delivery};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

const ROUTE: &str = "/ic/v1/crash";
const SPOOL_FILES: usize = 10;
const SPOOL_AGE: u64 = 7 * 86400;
const MAX_FRAMES: usize = 200;
const STR_MAX: usize = 256;

/// One frame: the code offset inside its binary, which the server maps to a function with the
/// release's symbol file.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The binary's file name only, such as `hushpen` (empty when unknown).
    pub image: String,
    /// `0x`-hex offset from the binary's load address.
    pub offset: String,
    /// The binary's id, such as `8C4E2A10-1B2C-3D4E-5F60-718293A4B5C6`: the server finds the release's
    /// symbol table by it. macOS: the Mach-O UUID. Linux: the first 16 bytes of the GNU build id, first
    /// three fields byte-swapped (the Breakpad and Sentry rule). Windows: the PDB GUID of the CodeView
    /// record, without the PDB age. Empty when the binary has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub debug_id: String,
    /// The nearest symbol the loader knows (dladdr), Rust names demangled. A stripped binary exports
    /// almost none, so this mostly names system frames; the server's symbol table wins when it has one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub symbol: String,
}

/// Exactly the JSON body that is sent.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CrashReport {
    #[serde(skip)]
    pub id: String,
    pub kind: String,
    pub message: String,
    pub file: String,
    pub line: u32,
    pub time: u64,
    pub version: String,
    pub build: String,
    pub os: String,
    pub os_major: u32,
    pub arch: String,
    pub frames: Vec<Frame>,
}

impl Client {
    /// Installs the panic hook. The previous hook still runs after it. Call once, early in `main`.
    pub fn install_panic_hook(&self) {
        let dir = self.dir.join("crashes");
        let enabled = self.enabled.clone();
        let (version, build) = (self.version.clone(), self.build.clone());
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if enabled.load(Ordering::SeqCst) {
                let message = info
                    .payload()
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| info.payload().downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                let (file, line) = info.location().map(|l| (l.file().to_string(), l.line())).unwrap_or_default();
                let r = report(&message, &file, line, &version, &build, frames(None));
                write_spool(&dir, &r);
                PANIC_SAVED.store(true, Ordering::SeqCst);
            }
            prev(info);
        }));
        fatal::install(self.dir.join("crashes"), self.enabled.clone(), self.version.clone(), self.build.clone());
    }

    /// Reports waiting on disk, oldest first. Files older than 7 days are deleted.
    pub fn pending_crashes(&self) -> Vec<CrashReport> {
        let dir = self.dir.join("crashes");
        let mut names: Vec<_> = fs::read_dir(&dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
        names.sort();
        let now = crate::now();
        names
            .into_iter()
            .filter_map(|n| {
                let p = dir.join(&n);
                let r: Option<CrashReport> = crate::read_json(&p);
                match r {
                    Some(mut r) if now.saturating_sub(r.time) <= SPOOL_AGE => {
                        r.id = n;
                        Some(r)
                    }
                    _ => {
                        let _ = fs::remove_file(&p);
                        None
                    }
                }
            })
            .collect()
    }

    /// Ask mode: sends one report the user approved, without the install id.
    pub fn send_crash(&self, id: &str) -> Delivery {
        self.send_spooled(id, false)
    }

    /// Deletes one report the user declined.
    pub fn discard_crash(&self, id: &str) {
        if let Some(p) = self.spool_path(id) {
            let _ = fs::remove_file(p);
        }
    }

    /// Auto mode: sends every waiting report, with the install id. Call at launch, off the UI thread.
    pub fn send_all_crashes(&self) -> Vec<Delivery> {
        self.pending_crashes().iter().map(|r| self.send_spooled(&r.id, true)).collect()
    }

    fn send_spooled(&self, id: &str, install: bool) -> Delivery {
        let Some(p) = self.spool_path(id) else { return Delivery::Rejected(404) };
        let Ok(body) = fs::read(&p) else { return Delivery::Rejected(404) };
        let _ = fs::remove_file(&p); // the queue owns it now
        self.enqueue_and_flush(ROUTE, &body, install, !install) // Ask mode: the user approved it
    }

    fn spool_path(&self, id: &str) -> Option<PathBuf> {
        let ok = !id.is_empty() && !id.starts_with('.') && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        ok.then(|| self.dir.join("crashes").join(id))
    }
}

/// Set once the panic hook saved a file, so the abort that may follow does not save a second one.
static PANIC_SAVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Fatal signals: save the crash file, then `_exit`, so the process never dies from the signal and
/// the OS crash dialog never shows (our prompt on the next launch replaces it). An unwinding panic
/// still ends the way it always did; a panic that aborts arrives here as SIGABRT.
// shortcut: a crash the handler never sees still goes to the OS crash reporter (a stack overflow on a
// thread C or Objective-C code made, with no alternate signal stack; any stack overflow on Linux; a
// kill by the OS); add a Mach exception port (macOS) or a per-thread 64 KB alternate stack (Linux) if
// those show up.
#[cfg(unix)]
mod fatal {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, OnceLock};

    const SIGNALS: [(i32, &str); 6] = [
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGILL, "SIGILL"),
        (libc::SIGFPE, "SIGFPE"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGABRT, "SIGABRT"),
    ];

    struct Ctx {
        dir: PathBuf,
        enabled: Arc<AtomicBool>,
        version: String,
        build: String,
    }

    static CTX: OnceLock<Ctx> = OnceLock::new();

    pub(super) fn install(dir: PathBuf, enabled: Arc<AtomicBool>, version: String, build: String) {
        if CTX.set(Ctx { dir, enabled, version, build }).is_err() {
            return;
        }
        // SAFETY: plain libc calls with zeroed, fully set structs; the stack is leaked on purpose and
        // lives as long as the process.
        unsafe {
            // std gives its own threads an alternate stack; give this thread one if it has none.
            let mut old: libc::stack_t = std::mem::zeroed();
            if libc::sigaltstack(std::ptr::null(), &mut old) == 0 && old.ss_flags & libc::SS_DISABLE != 0 {
                let size = 256 * 1024;
                let stack = Box::leak(vec![0u8; size].into_boxed_slice());
                let mut new: libc::stack_t = std::mem::zeroed();
                new.ss_sp = stack.as_mut_ptr().cast();
                new.ss_size = size;
                libc::sigaltstack(&new, std::ptr::null_mut());
            }
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handler as *const () as usize;
            // Linux: std's alternate stacks are SIGSTKSZ (8 KB), too small for the unwinder, so the
            // handler runs on the thread's own stack there (a stack overflow then dies by the signal).
            sa.sa_flags = libc::SA_SIGINFO | if cfg!(target_os = "linux") { 0 } else { libc::SA_ONSTACK };
            libc::sigemptyset(&mut sa.sa_mask);
            for (sig, _) in SIGNALS {
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
        }
    }

    extern "C" fn handler(sig: i32, _: *mut libc::siginfo_t, uc: *mut libc::c_void) {
        static ONCE: AtomicBool = AtomicBool::new(false);
        // Only the first fault saves; a fault while saving, or on a second thread, just ends.
        if !ONCE.swap(true, Ordering::SeqCst) && !(sig == libc::SIGABRT && PANIC_SAVED.load(Ordering::SeqCst)) {
            if let Some(c) = CTX.get().filter(|c| c.enabled.load(Ordering::SeqCst)) {
                let name = SIGNALS.iter().find(|(s, _)| *s == sig).map_or("signal", |(_, n)| n);
                // shortcut: the report allocates, which is not async-signal-safe; a crash inside the
                // allocator can lose the file (the process still ends without the OS dialog).
                let mut r = report(name, "", 0, &c.version, &c.build, frames(fault_pc(uc)));
                r.kind = "crash".into(); // the server's native-crash kind: no file or line, the signal name and frames
                write_spool(&c.dir, &r);
            }
        }
        // SAFETY: _exit is async-signal-safe and never returns.
        unsafe { libc::_exit(128 + sig) }
    }

    /// The instruction that faulted, read from the signal's saved registers (None where not wired up).
    #[allow(unreachable_code, unused_variables)]
    fn fault_pc(uc: *mut libc::c_void) -> Option<usize> {
        let uc = uc as *const libc::ucontext_t;
        if uc.is_null() {
            return None;
        }
        // SAFETY: the kernel passes a valid ucontext_t to an SA_SIGINFO handler; mcontext is checked for null.
        unsafe {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            return (*uc).uc_mcontext.as_ref().map(|m| m.__ss.__pc as usize);
            #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
            return (*uc).uc_mcontext.as_ref().map(|m| m.__ss.__rip as usize);
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            return Some((*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize);
            #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
            return Some((*uc).uc_mcontext.pc as usize);
        }
        None
    }
}

/// Windows: no signal handlers; it only turns off Windows' own crash box (SEM_NOGPFAULTERRORBOX).
#[cfg(windows)]
mod fatal {
    pub(super) fn install(_: std::path::PathBuf, _: std::sync::Arc<std::sync::atomic::AtomicBool>, _: String, _: String) {
        extern "system" {
            fn SetErrorMode(mode: u32) -> u32;
        }
        // SAFETY: sets a process flag, keeping the flags already set.
        unsafe {
            let old = SetErrorMode(0);
            SetErrorMode(old | 0x0002);
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod fatal {
    pub(super) fn install(_: std::path::PathBuf, _: std::sync::Arc<std::sync::atomic::AtomicBool>, _: String, _: String) {}
}

fn report(message: &str, file: &str, line: u32, version: &str, build: &str, frames: Vec<Frame>) -> CrashReport {
    CrashReport {
        id: String::new(),
        kind: "panic".into(),
        message: crate::scrub(message, STR_MAX),
        file: short_path(file),
        line,
        time: crate::now(),
        version: version.into(),
        build: build.into(),
        os: crate::os_name().into(),
        os_major: crate::os_major(),
        arch: crate::arch().into(),
        frames,
    }
}

/// A source path without the home folder: an absolute path keeps its last three parts
/// (`ureq-3.4.2/src/lib.rs`), a workspace-relative one stays as it is.
fn short_path(file: &str) -> String {
    let s = crate::scrub(file, 4096);
    let absolute = s.starts_with('/') || s.starts_with('~') || s.get(1..2) == Some(":");
    if !absolute {
        return s.chars().take(STR_MAX).collect();
    }
    let parts: Vec<&str> = s.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    parts[parts.len().saturating_sub(3)..].join("/").chars().take(STR_MAX).collect()
}

fn write_spool(dir: &std::path::Path, r: &CrashReport) {
    if crate::make_private_dir(dir).is_err() {
        return;
    }
    if fs::read_dir(dir).map(|rd| rd.count()).unwrap_or(0) >= SPOOL_FILES {
        return; // keep the first crashes; a crash loop must not fill the disk
    }
    if let Ok(b) = serde_json::to_vec(r) {
        let _ = crate::write_private(&dir.join(format!("{:010}-{}.json", r.time, crate::random_hex(4))), &b);
    }
}

/// The current stack. With `fault`, the stack starts at that instruction, so the signal handler's own
/// frames and `_sigtramp` are left out; when no frame matches it, every frame is kept.
fn frames(fault: Option<usize>) -> Vec<Frame> {
    let mut ips = vec![];
    backtrace::trace(|f| {
        ips.push((f.ip() as usize, f.module_base_address().map(|b| b as usize)));
        ips.len() < MAX_FRAMES + 64
    });
    // The unwound frame below _sigtramp can sit a few instructions off the faulting one (8 bytes on macOS
    // arm64), so match it within 64 bytes, then report the exact faulting address in its place.
    if let Some((pc, i)) = fault.and_then(|pc| ips.iter().position(|&(ip, _)| ip.abs_diff(pc) <= 64).map(|i| (pc, i))) {
        ips.drain(..i);
        ips[0].0 = pc;
    }
    let mut ids = vec![];
    ips.iter().take(MAX_FRAMES).map(|&(ip, base)| frame(ip, base, &mut ids)).collect()
}

/// Each image's id is read once per report: `ids` holds (image base, id).
#[allow(dead_code)]
fn image_id_once(ids: &mut Vec<(usize, String)>, base: *const u8) -> String {
    if let Some((_, id)) = ids.iter().find(|(b, _)| *b == base as usize) {
        return id.clone();
    }
    let id = image_id(base);
    ids.push((base as usize, id.clone()));
    id
}

/// `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX` from 16 bytes, in order.
#[allow(dead_code)]
fn uuid_text(u: &[u8; 16]) -> String {
    let hex: String = u.iter().map(|b| format!("{b:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// A GUID stored little-endian (Windows), or a GNU build id read as one (Breakpad and Sentry: the first
/// 16 bytes, zero-padded, with the first three fields byte-swapped).
#[allow(dead_code)]
fn le_guid_text(b: &[u8]) -> String {
    let mut g = [0u8; 16];
    let n = b.len().min(16);
    g[..n].copy_from_slice(&b[..n]);
    g[..4].reverse();
    g[4..6].reverse();
    g[6..8].reverse();
    uuid_text(&g)
}

/// The UUID in a loaded Mach-O image's LC_UUID load command, as `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX`.
/// Only plain reads of memory the loader already mapped: no lock, no system call.
#[cfg(target_os = "macos")]
fn image_id(header: *const u8) -> String {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const LC_UUID: u32 = 0x1b;
    let read = |p: *const u8| unsafe { (p as *const u32).read_unaligned() };
    // SAFETY: `header` is dladdr's fbase, the image's mach_header_64; its load commands follow it in
    // mapped memory, and every read stays inside sizeofcmds.
    unsafe {
        if read(header) != MH_MAGIC_64 {
            return String::new();
        }
        let (ncmds, size) = (read(header.add(16)), read(header.add(20)) as usize);
        let mut at = 0usize;
        for _ in 0..ncmds {
            let cmd = header.add(32 + at);
            let len = read(cmd.add(4)) as usize;
            if len < 8 || at + len > size {
                break;
            }
            if read(cmd) == LC_UUID && len >= 24 {
                return uuid_text(&*(cmd.add(8) as *const [u8; 16]));
            }
            at += len;
        }
    }
    String::new()
}

/// The GNU build id in a loaded 64-bit ELF image's PT_NOTE (NT_GNU_BUILD_ID), as `le_guid_text`.
/// Only plain reads of memory the loader already mapped: no lock, no system call.
#[cfg(target_os = "linux")]
fn image_id(header: *const u8) -> String {
    const PT_LOAD: u32 = 1;
    const PT_NOTE: u32 = 4;
    const NT_GNU_BUILD_ID: u32 = 3;
    let r16 = |p: *const u8| unsafe { (p as *const u16).read_unaligned() } as usize;
    let r32 = |p: *const u8| unsafe { (p as *const u32).read_unaligned() };
    let r64 = |p: *const u8| unsafe { (p as *const u64).read_unaligned() } as usize;
    // SAFETY: `header` is dladdr's fbase, where the loader mapped the segment that starts at file offset
    // 0 (the ELF header and, in the first page, the program headers). A note is read by its virtual
    // address, since patchelf (AppImage tools) moves notes into a new segment; every read is checked
    // to stay inside a loaded segment's file size.
    unsafe {
        if std::slice::from_raw_parts(header, 6) != b"\x7fELF\x02\x01" {
            return String::new(); // 64-bit little-endian only
        }
        let (phoff, phentsize, phnum) = (r64(header.add(32)), r16(header.add(54)), r16(header.add(56)));
        if phentsize < 56 || phoff < 64 || phoff + phnum * phentsize > 4096 {
            return String::new(); // the program headers sit in the first page in every linker's output
        }
        let ph = |i: usize| header.add(phoff + i * phentsize);
        let loads = || (0..phnum).map(ph).filter(|&p| r32(p) == PT_LOAD);
        let Some(base) = loads().find(|&p| r64(p.add(8)) == 0).map(|p| r64(p.add(16))) else { return String::new() };
        let loaded = |vaddr: usize, len: usize| loads().any(|p| r64(p.add(16)) <= vaddr && vaddr.saturating_add(len) <= r64(p.add(16)) + r64(p.add(32)));
        for p in (0..phnum).map(ph).filter(|&p| r32(p) == PT_NOTE) {
            let (vaddr, len) = (r64(p.add(16)), r64(p.add(32)));
            if vaddr < base || !loaded(vaddr, len) {
                continue;
            }
            let (mut at, end) = (vaddr - base, vaddr - base + len);
            while at + 12 <= end {
                let (namesz, descsz, kind) = (r32(header.add(at)) as usize, r32(header.add(at + 4)) as usize, r32(header.add(at + 8)));
                let desc = at + 12 + namesz.next_multiple_of(4);
                if desc + descsz > end {
                    break;
                }
                if kind == NT_GNU_BUILD_ID && namesz == 4 && std::slice::from_raw_parts(header.add(at + 12), 4) == b"GNU\0" {
                    return le_guid_text(std::slice::from_raw_parts(header.add(desc), descsz));
                }
                at = desc + descsz.next_multiple_of(4);
            }
        }
    }
    String::new()
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn image_id(_: *const u8) -> String {
    String::new()
}

#[cfg(unix)]
fn frame(ip: usize, _base: Option<usize>, ids: &mut Vec<(usize, String)>) -> Frame {
    #[repr(C)]
    struct DlInfo {
        fname: *const std::ffi::c_char,
        fbase: *const u8,
        sname: *const std::ffi::c_char,
        saddr: *const u8,
    }
    extern "C" {
        fn dladdr(addr: *const u8, info: *mut DlInfo) -> i32;
    }
    let mut info = DlInfo { fname: std::ptr::null(), fbase: std::ptr::null(), sname: std::ptr::null(), saddr: std::ptr::null() };
    // SAFETY: dladdr only reads the address and fills the struct; fname is a NUL-terminated C string or null.
    let found = unsafe { dladdr(ip as *const u8, &mut info) } != 0 && !info.fbase.is_null();
    if !found {
        return Frame { image: String::new(), offset: format!("{ip:#x}"), debug_id: String::new(), symbol: String::new() };
    }
    let path = if info.fname.is_null() { String::new() } else { unsafe { std::ffi::CStr::from_ptr(info.fname) }.to_string_lossy().to_string() };
    let image = path.rsplit(['/', '\\']).next().unwrap_or("").chars().take(STR_MAX).collect();
    // The image header itself (`__mh_execute_header` in a stripped app) names nothing; skip it.
    let symbol = if info.sname.is_null() || info.saddr == info.fbase {
        String::new()
    } else {
        // SAFETY: a non-null sname is a NUL-terminated C string owned by the loader.
        let raw = unsafe { std::ffi::CStr::from_ptr(info.sname) }.to_bytes();
        format!("{:#}", backtrace::SymbolName::new(raw)).chars().take(STR_MAX).collect()
    };
    Frame { image, offset: format!("{:#x}", ip - info.fbase as usize), debug_id: image_id_once(ids, info.fbase), symbol }
}

/// The PDB GUID in a loaded PE image's CodeView (RSDS) debug record, as `le_guid_text`. The PDB age is
/// left out: the server's id has no room for it, and a clean release link writes a new GUID anyway.
/// A binary linked without `/DEBUG` (Rust's `strip = "symbols"` or `"debuginfo"`) has no record.
#[cfg(windows)]
fn image_id(base: *const u8) -> String {
    const IMAGE_DIRECTORY_ENTRY_DEBUG: usize = 6;
    const IMAGE_DEBUG_TYPE_CODEVIEW: u32 = 2;
    const RSDS: u32 = u32::from_le_bytes(*b"RSDS");
    let r16 = |p: *const u8| unsafe { (p as *const u16).read_unaligned() };
    let r32 = |p: *const u8| unsafe { (p as *const u32).read_unaligned() };
    // SAFETY: `base` is the module handle, the mapped image's DOS header; the loader maps the headers
    // and every RVA below as one image, and each RVA is checked to be non-zero and inside SizeOfImage.
    unsafe {
        if r16(base) != 0x5a4d {
            return String::new(); // "MZ"
        }
        let nt = base.add(r32(base.add(0x3c)) as usize);
        if r32(nt) != 0x4550 {
            return String::new(); // "PE\0\0"
        }
        let opt = nt.add(24);
        let (size_of_image, dirs) = match r16(opt) {
            0x20b => (r32(opt.add(56)), opt.add(112)), // PE32+
            0x10b => (r32(opt.add(56)), opt.add(96)),  // PE32
            _ => return String::new(),
        };
        if (r32(dirs.sub(4)) as usize) <= IMAGE_DIRECTORY_ENTRY_DEBUG {
            return String::new();
        }
        let inside = |rva: u32, len: u32| rva != 0 && rva.checked_add(len).is_some_and(|end| end <= size_of_image);
        let (rva, size) = (r32(dirs.add(8 * IMAGE_DIRECTORY_ENTRY_DEBUG)), r32(dirs.add(8 * IMAGE_DIRECTORY_ENTRY_DEBUG + 4)));
        if !inside(rva, size) {
            return String::new();
        }
        for i in 0..(size / 28) as usize {
            let d = base.add(rva as usize + i * 28);
            let (kind, len, data) = (r32(d.add(12)), r32(d.add(16)), r32(d.add(20)));
            if kind == IMAGE_DEBUG_TYPE_CODEVIEW && len >= 24 && inside(data, len) && r32(base.add(data as usize)) == RSDS {
                return le_guid_text(std::slice::from_raw_parts(base.add(data as usize + 4), 16));
            }
        }
    }
    String::new()
}

/// Windows: the module that holds the address (its file name, base, and PDB GUID). No symbol name: a
/// release binary exports almost none.
#[cfg(windows)]
fn frame(ip: usize, _base: Option<usize>, ids: &mut Vec<(usize, String)>) -> Frame {
    const FROM_ADDRESS: u32 = 0x4;
    const UNCHANGED_REFCOUNT: u32 = 0x2;
    extern "system" {
        fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *const u8) -> i32;
        fn GetModuleFileNameW(module: *const u8, name: *mut u16, size: u32) -> u32;
    }
    let mut module: *const u8 = std::ptr::null();
    // SAFETY: with FROM_ADDRESS the name argument is read as an address inside a module; the handle is
    // borrowed (no ref count change) and only used while the module stays loaded during this report.
    if unsafe { GetModuleHandleExW(FROM_ADDRESS | UNCHANGED_REFCOUNT, ip as *const u16, &mut module) } == 0 || module.is_null() {
        return Frame { image: String::new(), offset: format!("{ip:#x}"), debug_id: String::new(), symbol: String::new() };
    }
    let mut buf = [0u16; 1024];
    // SAFETY: writes at most buf.len() UTF-16 units into buf and returns how many.
    let n = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    let image = path.rsplit(['/', '\\']).next().unwrap_or("").chars().take(STR_MAX).collect();
    Frame { image, offset: format!("{:#x}", ip - module as usize), debug_id: image_id_once(ids, module), symbol: String::new() }
}

#[cfg(not(any(unix, windows)))]
fn frame(ip: usize, base: Option<usize>, _: &mut Vec<(usize, String)>) -> Frame {
    Frame { image: String::new(), offset: format!("{:#x}", base.map_or(ip, |b| ip - b)), debug_id: String::new(), symbol: String::new() }
}

#[cfg(not(any(unix, windows)))]
fn image_id(_: *const u8) -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    #[test]
    fn short_path_drops_home() {
        assert_eq!(short_path("crates/app/src/main.rs"), "crates/app/src/main.rs");
        assert_eq!(short_path("/Users/alice/.cargo/registry/src/idx/ureq-3.4.2/src/lib.rs"), "ureq-3.4.2/src/lib.rs");
        assert_eq!(short_path("C:\\Users\\bob\\x\\src\\a.rs"), "x/src/a.rs");
    }

    #[test]
    fn panic_is_spooled_then_sent_on_next_launch() {
        let d = tempdir("crash");
        let m = Mock::default();
        let c = client(&d, &m);
        c.install_panic_hook();
        let _ = std::panic::catch_unwind(|| panic!("open /Users/alice/secret.txt failed"));
        let _ = std::panic::take_hook(); // restore the default for other tests
        assert!(m.sent.lock().unwrap().is_empty(), "nothing is sent from the crashing process");

        let next = client(&d, &m);
        let p = next.pending_crashes();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].message, "open ~/secret.txt failed");
        assert!(p[0].file.ends_with("crash.rs"));
        assert!(!p[0].frames.is_empty());
        assert!(p[0].frames.iter().all(|f| !f.image.contains('/')));

        assert_eq!(next.send_crash(&p[0].id), Delivery::Sent);
        assert!(next.pending_crashes().is_empty());
        let sent = m.sent.lock().unwrap();
        assert_eq!(sent[0].0, "https://x.test/ic/v1/crash");
        assert!(sent[0].1.iter().all(|(k, _)| k != "X-IC-Install"), "Ask mode sends no install id");
        let v: serde_json::Value = serde_json::from_slice(&sent[0].2).unwrap();
        let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["arch", "build", "file", "frames", "kind", "line", "message", "os", "os_major", "time", "version"]);
    }

    /// Runs only inside the child process `signal_crash_starts_at_the_fault` starts.
    #[test]
    fn signal_crash_child() {
        let Some(dir) = std::env::var_os("IC_CRASH_CHILD") else { return };
        client(std::path::Path::new(&dir), &Mock::default()).install_panic_hook();
        // SAFETY: not safe on purpose: the fault is what this test reports.
        unsafe { std::ptr::null_mut::<u8>().write_volatile(1) }
    }

    #[cfg(unix)]
    #[test]
    fn signal_crash_starts_at_the_fault() {
        let d = tempdir("signal");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["crash::tests::signal_crash_child", "--exact", "--test-threads=1"])
            .env("IC_CRASH_CHILD", &d)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success());
        let p = client(&d, &Mock::default()).pending_crashes();
        assert_eq!(p.len(), 1);
        let (r, exe) = (&p[0], std::env::current_exe().unwrap());
        assert_eq!(r.kind, "crash");
        assert!(r.message == "SIGSEGV" || r.message == "SIGBUS", "{}", r.message);
        // The first frame is the faulting write in this test binary, not the handler or _sigtramp.
        assert_eq!(r.frames[0].image, exe.file_name().unwrap().to_string_lossy());
        assert!(r.frames.iter().all(|f| f.symbol != "_sigtramp" && f.symbol != "__restore_rt"), "{:?}", r.frames);
        let id = &r.frames[0].debug_id;
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert!(id.len() == 36 && id.chars().filter(|&c| c == '-').count() == 4, "{id}");
        }
        // Linux: the same id the build id gives with the Breakpad rule, read from the file by readelf.
        if cfg!(target_os = "linux") {
            let out = std::process::Command::new("readelf").arg("-n").arg(&exe).output().expect("readelf (binutils)");
            let text = String::from_utf8_lossy(&out.stdout);
            let hex = text.lines().find_map(|l| l.trim().strip_prefix("Build ID: ")).expect("readelf shows a build id");
            let bytes: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
            assert_eq!(*id, le_guid_text(&bytes));
        }
        if cfg!(target_os = "macos") {
            assert!(r.frames[0].symbol.ends_with("signal_crash_child"), "{:?}", r.frames[0]);
            assert!(r.frames.iter().any(|f| !f.symbol.is_empty()), "system frames carry names: {:?}", r.frames);
        }
    }

    #[test]
    fn build_id_uses_the_breakpad_rule() {
        // Sentry's documented example: ELF build id b5381a45... is debug id 451a38b5-0679-79d2-0738-22a5ceb24c4b.
        let build_id = [0xb5, 0x38, 0x1a, 0x45, 0x79, 0x06, 0xd2, 0x79, 0x07, 0x38, 0x22, 0xa5, 0xce, 0xb2, 0x4c, 0x4b, 0xfe, 0xf9, 0x4d, 0xdb];
        assert_eq!(le_guid_text(&build_id), "451A38B5-0679-79D2-0738-22A5CEB24C4B");
        assert_eq!(le_guid_text(&[1, 2]), "00000201-0000-0000-0000-000000000000"); // short ids are zero-padded
    }

    #[test]
    fn discard_and_bad_ids() {
        let d = tempdir("discard");
        let c = client(&d, &Mock::default());
        write_spool(&d.join("crashes"), &report("x", "a.rs", 1, "1", "1", vec![]));
        let id = c.pending_crashes()[0].id.clone();
        assert_eq!(c.send_crash("../state.json"), Delivery::Rejected(404));
        c.discard_crash(&id);
        assert!(c.pending_crashes().is_empty());
    }
}
