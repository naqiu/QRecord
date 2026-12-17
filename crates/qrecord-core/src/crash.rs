//! Last-resort crash handling, using raw Win32 FFI only.
//!
//! The unhandled-exception filter must be async-signal-safe in spirit: no
//! allocation, no locks, no Rust panic path. It hands the work to a small
//! watchdog thread that was created at startup, because `MiniDumpWriteDump`
//! fails with `ERROR_NOACCESS` when called from the faulting thread itself.
//!
//! On a crash:
//!   1. the filter stores the exception pointers and signals the watchdog;
//!   2. the watchdog writes `crash-<pid>-<tick>.dmp` via `MiniDumpWriteDump`;
//!   3. the filter writes `crash-<pid>-<tick>.txt` with the exception code,
//!      address, thread id and the dump result, then lets Windows Error
//!      Reporting run (`EXCEPTION_CONTINUE_SEARCH`).
//!
//! The media pipeline does not depend on this handler to save footage — every
//! fragment is already fsynced by `qrecord-mux`. This is for diagnosis.

use std::ffi::c_void;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering};

#[repr(C)]
pub struct ExceptionPointers {
    pub exception_record: *mut c_void,
    pub context_record: *mut c_void,
}

#[repr(C)]
struct ExceptionRecordHead {
    exception_code: u32,
    exception_flags: u32,
    exception_record: *mut c_void,
    exception_address: *mut c_void,
    number_parameters: u32,
}

#[repr(C)]
struct MinidumpExceptionInformation {
    thread_id: u32,
    exception_pointers: *mut ExceptionPointers,
    client_pointers: i32,
}

type Filter = unsafe extern "system" fn(*mut ExceptionPointers) -> i32;

const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ_WRITE: u32 = 0x0000_0003;
const CREATE_ALWAYS: u32 = 2;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const INVALID_HANDLE_VALUE: *mut c_void = usize::MAX as *mut c_void;
const MINIDUMP_NORMAL_WITH_THREAD_INFO: u32 = 0x0000_0000 | 0x0000_1000;
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const INFINITE: u32 = 0xFFFF_FFFF;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetUnhandledExceptionFilter(filter: Option<Filter>) -> *mut c_void;
    fn GetCurrentProcess() -> *mut c_void;
    fn GetCurrentProcessId() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    fn WriteFile(
        h: *mut c_void,
        buf: *const u8,
        len: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn CloseHandle(h: *mut c_void) -> i32;
    fn GetTickCount64() -> u64;
    fn GetLastError() -> u32;
    fn CreateEventW(
        attrs: *mut c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn SetEvent(h: *mut c_void) -> i32;
    fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
}

#[link(name = "dbghelp")]
unsafe extern "system" {
    fn SymInitialize(
        hprocess: *mut c_void,
        user_search_path: *const u8,
        invade_process: i32,
    ) -> i32;
    fn MiniDumpWriteDump(
        hprocess: *mut c_void,
        pid: u32,
        hfile: *mut c_void,
        dump_type: u32,
        exception_param: *mut MinidumpExceptionInformation,
        user_stream_param: *mut c_void,
        callback_param: *mut c_void,
    ) -> i32;
}

struct CrashCtx {
    report: Vec<u16>,
    dump: Vec<u16>,
    crash_event: *mut c_void,
    done_event: *mut c_void,
}

// The raw event handles are process-lifetime OS handles.
unsafe impl Send for CrashCtx {}
unsafe impl Sync for CrashCtx {}

static CTX: OnceLock<CrashCtx> = OnceLock::new();
static IN_HANDLER: AtomicBool = AtomicBool::new(false);
static CRASH_EP: AtomicPtr<ExceptionPointers> = AtomicPtr::new(std::ptr::null_mut());
static DUMP_OK: AtomicI32 = AtomicI32::new(-1);
static DUMP_ERR: AtomicU32 = AtomicU32::new(0);

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Install the unhandled-exception filter and start the dump watchdog.
/// Returns false if the crash directory cannot be created or already installed.
pub fn install(crash_dir: &Path) -> bool {
    if std::fs::create_dir_all(crash_dir).is_err() {
        return false;
    }
    let pid = unsafe { GetCurrentProcessId() };
    let tick = unsafe { GetTickCount64() };
    let report = crash_dir.join(format!("crash-{pid}-{tick}.txt"));
    let dump = crash_dir.join(format!("crash-{pid}-{tick}.dmp"));
    let crash_event = unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null()) };
    let done_event = unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null()) };
    if crash_event.is_null() || done_event.is_null() {
        return false;
    }
    let ctx = CrashCtx {
        report: wide(&report),
        dump: wide(&dump),
        crash_event,
        done_event,
    };
    if CTX.set(ctx).is_err() {
        return false; // already installed
    }
    let spawned = std::thread::Builder::new()
        .name("qrecord.crashwatch".into())
        .spawn(|| unsafe {
            let Some(ctx) = CTX.get() else { return };
            SymInitialize(GetCurrentProcess(), std::ptr::null(), 0);
            loop {
                WaitForSingleObject(ctx.crash_event, INFINITE);
                // Write the minidump from this healthy thread.
                let hd = CreateFileW(
                    ctx.dump.as_ptr(),
                    GENERIC_WRITE,
                    FILE_SHARE_READ_WRITE,
                    std::ptr::null_mut(),
                    CREATE_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                );
                if hd == INVALID_HANDLE_VALUE {
                    DUMP_ERR.store(GetLastError(), Ordering::SeqCst);
                } else {
                    let ep = CRASH_EP.load(Ordering::SeqCst);
                    let mut info = MinidumpExceptionInformation {
                        thread_id: GetCurrentThreadId(),
                        exception_pointers: ep,
                        client_pointers: 1, // pointers are in this (the caller's) address space
                    };
                    let mut ok = MiniDumpWriteDump(
                        GetCurrentProcess(),
                        GetCurrentProcessId(),
                        hd,
                        MINIDUMP_NORMAL_WITH_THREAD_INFO,
                        if ep.is_null() {
                            std::ptr::null_mut()
                        } else {
                            &mut info
                        },
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    );
                    if ok == 0 {
                        DUMP_ERR.store(GetLastError(), Ordering::SeqCst);
                        // Some dbghelp builds refuse exception information taken
                        // from a handler; the stacks alone are still worth a dump.
                        CloseHandle(hd);
                        let hd = CreateFileW(
                            ctx.dump.as_ptr(),
                            GENERIC_WRITE,
                            FILE_SHARE_READ_WRITE,
                            std::ptr::null_mut(),
                            CREATE_ALWAYS,
                            FILE_ATTRIBUTE_NORMAL,
                            std::ptr::null_mut(),
                        );
                        if hd != INVALID_HANDLE_VALUE {
                            ok = MiniDumpWriteDump(
                                GetCurrentProcess(),
                                GetCurrentProcessId(),
                                hd,
                                MINIDUMP_NORMAL_WITH_THREAD_INFO,
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                            );
                            if ok == 0 {
                                DUMP_ERR.store(GetLastError(), Ordering::SeqCst);
                            }
                            CloseHandle(hd);
                        }
                    }
                    DUMP_OK.store(ok, Ordering::SeqCst);
                }
                SetEvent(ctx.done_event);
            }
        })
        .is_ok();
    if !spawned {
        return false;
    }
    unsafe {
        SetUnhandledExceptionFilter(Some(unhandled_filter));
    }
    true
}

fn hex(mut v: u64, out: &mut [u8], mut pos: usize) -> usize {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    if v == 0 {
        if pos < out.len() {
            out[pos] = b'0';
            pos += 1;
        }
        return pos;
    }
    let mut tmp = [0u8; 16];
    let mut n = 0;
    while v > 0 && n < 16 {
        tmp[n] = DIGITS[(v & 0xF) as usize];
        v >>= 4;
        n += 1;
    }
    while n > 0 && pos < out.len() {
        n -= 1;
        out[pos] = tmp[n];
        pos += 1;
    }
    pos
}

fn append(out: &mut [u8], pos: &mut usize, s: &[u8]) {
    for &b in s {
        if *pos < out.len() {
            out[*pos] = b;
            *pos += 1;
        }
    }
}

unsafe extern "system" fn unhandled_filter(ep: *mut ExceptionPointers) -> i32 {
    unsafe {
        if IN_HANDLER.swap(true, Ordering::SeqCst) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let Some(ctx) = CTX.get() else {
            return EXCEPTION_CONTINUE_SEARCH;
        };
        CRASH_EP.store(ep, Ordering::SeqCst);
        // Hand off to the watchdog and wait for it (bounded) so the dump is complete.
        SetEvent(ctx.crash_event);
        WaitForSingleObject(ctx.done_event, 5000);

        let mut code: u32 = 0;
        let mut address: u64 = 0;
        if !ep.is_null() && !(*ep).exception_record.is_null() {
            let rec = (*ep).exception_record as *const ExceptionRecordHead;
            code = (*rec).exception_code;
            address = (*rec).exception_address as u64;
        }

        let h = CreateFileW(
            ctx.report.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ_WRITE,
            std::ptr::null_mut(),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        );
        if h != INVALID_HANDLE_VALUE {
            let mut buf = [0u8; 256];
            let mut pos = 0usize;
            append(&mut buf, &mut pos, b"QRecord crash report\ncode=0x");
            pos = hex(code as u64, &mut buf, pos);
            append(&mut buf, &mut pos, b"\naddress=0x");
            pos = hex(address, &mut buf, pos);
            append(&mut buf, &mut pos, b"\npid=");
            pos = hex(GetCurrentProcessId() as u64, &mut buf, pos);
            append(&mut buf, &mut pos, b"\nthread=");
            pos = hex(GetCurrentThreadId() as u64, &mut buf, pos);
            append(&mut buf, &mut pos, b"\ndump_ok=");
            pos = hex(DUMP_OK.load(Ordering::SeqCst) as u64, &mut buf, pos);
            append(&mut buf, &mut pos, b"\ndump_err=0x");
            pos = hex(DUMP_ERR.load(Ordering::SeqCst) as u64, &mut buf, pos);
            append(&mut buf, &mut pos, b"\n");
            let mut written = 0u32;
            WriteFile(
                h,
                buf.as_ptr(),
                pos as u32,
                &mut written,
                std::ptr::null_mut(),
            );
            CloseHandle(h);
        }

        EXCEPTION_CONTINUE_SEARCH
    }
}

/// Diagnostic: write a minidump from the healthy calling thread (no exception
/// information). Used by the self-test binary to tell an environment problem
/// from a handler problem. Returns `(MiniDumpWriteDump result, GetLastError)`.
pub fn healthcheck_dump(path: &Path) -> (i32, u32) {
    unsafe {
        let w = wide(path);
        let h = CreateFileW(
            w.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ_WRITE,
            std::ptr::null_mut(),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return (-1, GetLastError());
        }
        SymInitialize(GetCurrentProcess(), std::ptr::null(), 0);
        let ok = MiniDumpWriteDump(
            GetCurrentProcess(),
            GetCurrentProcessId(),
            h,
            MINIDUMP_NORMAL_WITH_THREAD_INFO,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        let err = if ok == 0 { GetLastError() } else { 0 };
        CloseHandle(h);
        (ok, err)
    }
}

/// Deliberately fault (write to address 0x10) to verify the handler end to end.
/// Used only by the `crash-selftest` binary, never linked into the app.
pub fn trigger_test_crash() -> ! {
    unsafe {
        std::ptr::write_volatile(0x10 as *mut u8, 1);
    }
    loop {
        std::hint::spin_loop();
    }
}
