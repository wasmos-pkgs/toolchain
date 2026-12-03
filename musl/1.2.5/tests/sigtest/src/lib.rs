//! A host that plays the kernel's side of ABI v2 signal delivery (`docs/abi.md` section 10)
//! for one single-threaded, statically linked program.
//!
//! It exists so that libc's side (`__submilli_signal_poll`, the syscall epilogue, the handler
//! depth in `jmp_buf`) can be run before the real kernel implements `SYS_sigdeliver`. It is
//! also a small executable statement of what the kernel has to do: see [`Host::sigdeliver`]
//! and [`Host::rt_sigreturn`].
//!
//! Only what the test programs need is implemented. Unknown syscalls return `-ENOSYS`.

use wasmtime::{
    Caller, Config, Engine, Error, ExternType, Global, GlobalType, Linker, Memory, MemoryType,
    Module, Mutability, Result, Store, Val, ValType,
};

const PAGE: u64 = 65_536;

// Kernel block (docs/abi.md section 6).
const KB_STATE: u64 = 0;
const KB_SIGNAL_PENDING: u64 = 4;
const KB_SIG_DEPTH: u64 = 40;

// Signal frame (docs/abi.md section 10.5).
const FRAME_BYTES: u64 = 400;
const FRAME_HANDLER: u64 = 0;
const FRAME_FLAGS: u64 = 8;
const FRAME_SIGNO: u64 = 12;
const FRAME_INFO: u64 = 32;
const FRAME_UC: u64 = 160;
const UC_STACK: u64 = 16;
const UC_SIGMASK: u64 = 40;
const UC_MCONTEXT: u64 = 168;

const RESTART: i64 = -512;
const EINTR: i64 = 4;
const EINVAL: i64 = 22;
const ENOSYS: i64 = 38;
const EPERM: i64 = 1;
const ENOTTY: i64 = 25;
const ENOMEM: i64 = 12;

/// Numbers that libc's `syscall()` passes through the generic `SYS__syscall` import, because
/// the number is only known at run time. Only those the test programs pass to `syscall()`.
const GENERIC: &[(i64, &str)] = &[
    (25, "SYS_fcntl"),
    (64, "SYS_write"),
    (129, "SYS_kill"),
    (130, "SYS_tkill"),
    (131, "SYS_tgkill"),
    (172, "SYS_getpid"),
    (178, "SYS_gettid"),
];

const SIGKILL: u32 = 9;
const SIGALRM: u32 = 14;
const SIGCHLD: u32 = 17;
const SIGCONT: u32 = 18;
const SIGSTOP: u32 = 19;
const SIGURG: u32 = 23;
const SIGWINCH: u32 = 28;

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

const SA_ONSTACK: u64 = 0x0800_0000;
const SA_RESTART: u64 = 0x1000_0000;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;

const SS_ONSTACK: i32 = 1;
const SS_DISABLE: i32 = 2;

const SI_USER: i32 = 0;
const SI_TKILL: i32 = -6;

fn bit(sig: u32) -> u64 {
    1_u64 << (sig - 1)
}

const UNBLOCKABLE: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));

#[derive(Clone, Copy, Default)]
struct Action {
    handler: u64,
    flags: u64,
    mask: u64,
}

#[derive(Clone, Copy)]
struct AltStack {
    sp: u64,
    size: u64,
    flags: i32,
}

/// What the program did, for comparison with the expected output.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    /// Bytes written to file descriptors 1 and 2, plus the host's own probe lines.
    pub output: String,
    /// Exit status, or 128 + signal when a signal's default action ended the process.
    pub status: i32,
}

pub struct Host {
    memory: Option<Memory>,
    stack_pointer: Option<Global>,
    kb: u64,
    actions: [Action; 65],
    blocked: u64,
    pending: u64,
    /// `si_code` of each pending signal.
    codes: [i32; 65],
    /// Set by `rt_sigsuspend`: the mask to save in the next frame instead of the current one.
    suspend_saved: Option<u64>,
    alt: AltStack,
    alarm_armed: bool,
    stdin: Vec<u8>,
    output: Vec<u8>,
    exit: Option<i32>,
    mmap_next: u64,
    mmap_end: u64,
}

impl Host {
    fn mem(&self) -> Memory {
        self.memory.expect("memory set before the program runs")
    }
}

fn read_bytes(caller: &Caller<'_, Host>, addr: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0_u8; len];
    caller
        .data()
        .mem()
        .read(caller, usize::try_from(addr)?, &mut buf)
        .map_err(|_| Error::msg(format!("guest read out of bounds at {addr:#x}")))?;
    Ok(buf)
}

fn read_u64(caller: &Caller<'_, Host>, addr: u64) -> Result<u64> {
    let b = read_bytes(caller, addr, 8)?;
    Ok(u64::from_le_bytes(b.try_into().expect("8 bytes")))
}

fn read_u32(caller: &Caller<'_, Host>, addr: u64) -> Result<u32> {
    let b = read_bytes(caller, addr, 4)?;
    Ok(u32::from_le_bytes(b.try_into().expect("4 bytes")))
}

fn write_bytes(caller: &mut Caller<'_, Host>, addr: u64, bytes: &[u8]) -> Result<()> {
    let mem = caller.data().mem();
    mem.write(caller, usize::try_from(addr)?, bytes)
        .map_err(|_| Error::msg(format!("guest write out of bounds at {addr:#x}")))
}

fn write_u64(caller: &mut Caller<'_, Host>, addr: u64, v: u64) -> Result<()> {
    write_bytes(caller, addr, &v.to_le_bytes())
}

fn write_u32(caller: &mut Caller<'_, Host>, addr: u64, v: u32) -> Result<()> {
    write_bytes(caller, addr, &v.to_le_bytes())
}

/// Signals whose default action is to do nothing.
fn default_ignored(sig: u32) -> bool {
    matches!(sig, SIGCHLD | SIGCONT | SIGURG | SIGWINCH)
}

impl Host {
    /// Unblocked pending signals that have a handler.
    fn deliverable(&self) -> u64 {
        let mut set = 0;
        for sig in 1..=64_u32 {
            let b = bit(sig);
            if self.pending & b != 0 && self.blocked & b == 0 && self.actions[sig as usize].handler > SIG_IGN
            {
                set |= b;
            }
        }
        set
    }

    /// Carry out default and ignore actions for unblocked pending signals. Returns the exit
    /// status if one of them ends the process.
    fn default_actions(&mut self) -> Option<i32> {
        for sig in 1..=64_u32 {
            let b = bit(sig);
            if self.pending & b == 0 || self.blocked & b != 0 {
                continue;
            }
            let handler = self.actions[sig as usize].handler;
            if handler == SIG_IGN || (handler == SIG_DFL && default_ignored(sig)) {
                self.pending &= !b;
            } else if handler == SIG_DFL {
                return Some(128 + sig as i32);
            }
        }
        None
    }

    fn raise(&mut self, sig: u32, code: i32) {
        self.pending |= bit(sig);
        self.codes[sig as usize] = code;
    }

    fn on_alt_stack(&self, sp: u64) -> bool {
        self.alt.flags & SS_DISABLE == 0 && sp > self.alt.sp && sp <= self.alt.sp + self.alt.size
    }

    /// `SYS_sigdeliver(sp)`: take the next deliverable signal and build its frame.
    fn sigdeliver(caller: &mut Caller<'_, Host>, sp: u64) -> Result<i64> {
        let set = caller.data().deliverable();
        if set == 0 {
            let kb = caller.data().kb;
            write_u32(caller, kb + KB_SIGNAL_PENDING, 0)?;
            return Ok(0);
        }
        let sig = set.trailing_zeros() + 1;
        let (action, code, saved_mask, alt, was_on_alt) = {
            let h = caller.data_mut();
            h.pending &= !bit(sig);
            let action = h.actions[sig as usize];
            let saved = h.suspend_saved.take().unwrap_or(h.blocked);
            (action, h.codes[sig as usize], saved, h.alt, h.on_alt_stack(sp))
        };

        // 1. Choose the stack.
        let use_alt = action.flags & SA_ONSTACK != 0 && alt.flags & SS_DISABLE == 0 && !was_on_alt;
        let top = if use_alt { alt.sp + alt.size } else { sp };
        let frame = (top - FRAME_BYTES) & !15;

        // 2. Write the frame.
        write_bytes(caller, frame, &[0_u8; FRAME_BYTES as usize])?;
        write_u64(caller, frame + FRAME_HANDLER, action.handler)?;
        write_u32(caller, frame + FRAME_FLAGS, action.flags as u32)?;
        write_u32(caller, frame + FRAME_SIGNO, sig)?;
        // siginfo_t: si_signo, si_errno, si_code, then the sender for kill and tkill.
        write_u32(caller, frame + FRAME_INFO, sig)?;
        write_u32(caller, frame + FRAME_INFO + 8, code as u32)?;
        write_u32(caller, frame + FRAME_INFO + 16, 1)?; // si_pid
        let uc = frame + FRAME_UC;
        write_u64(caller, uc + UC_STACK, alt.sp)?;
        let ss_flags = if alt.flags & SS_DISABLE != 0 {
            SS_DISABLE
        } else if was_on_alt {
            SS_ONSTACK
        } else {
            0
        };
        write_u32(caller, uc + UC_STACK + 8, ss_flags as u32)?;
        write_u64(caller, uc + UC_STACK + 16, alt.size)?;
        write_u64(caller, uc + UC_SIGMASK, saved_mask)?;
        write_u64(caller, uc + UC_MCONTEXT, sp)?;

        // 3. The handler's mask. 4. One-shot handlers.
        let h = caller.data_mut();
        h.blocked |= action.mask;
        if action.flags & SA_NODEFER == 0 {
            h.blocked |= bit(sig);
        }
        h.blocked &= !UNBLOCKABLE;
        if action.flags & SA_RESETHAND != 0 {
            h.actions[sig as usize] = Action::default();
        }
        Ok(frame as i64)
    }

    /// `SYS_rt_sigreturn(frame)`: restore the mask saved in the frame.
    fn rt_sigreturn(caller: &mut Caller<'_, Host>, frame: u64) -> Result<i64> {
        let mask = read_u64(caller, frame + FRAME_UC + UC_SIGMASK)?;
        caller.data_mut().blocked = mask & !UNBLOCKABLE;
        Ok(0)
    }

    /// A blocking syscall with an alarm armed: the alarm fires instead of the call
    /// completing. Returns what the interrupted call returns.
    fn interrupted_by_alarm(&mut self, restartable: bool) -> Option<i64> {
        if !self.alarm_armed {
            return None;
        }
        self.alarm_armed = false;
        self.raise(SIGALRM, SI_USER);
        let action = self.actions[SIGALRM as usize];
        if self.deliverable() & bit(SIGALRM) == 0 {
            return None;
        }
        // The kernel decides here, at the moment of interruption (docs/abi.md section 5.5).
        Some(if restartable && action.flags & SA_RESTART != 0 {
            RESTART
        } else {
            -EINTR
        })
    }
}

fn syscall(caller: &mut Caller<'_, Host>, name: &str, a: &[i64]) -> Result<i64> {
    let arg = |i: usize| a.get(i).copied().unwrap_or(0);
    let uarg = |i: usize| arg(i) as u64;
    Ok(match name {
        "SYS_write" => {
            let bytes = read_bytes(caller, uarg(1), usize::try_from(arg(2))?)?;
            caller.data_mut().output.extend_from_slice(&bytes);
            arg(2)
        }
        "SYS_writev" => {
            let mut total = 0_i64;
            for i in 0..uarg(2) {
                let base = read_u64(caller, uarg(1) + i * 16)?;
                let len = read_u64(caller, uarg(1) + i * 16 + 8)?;
                let bytes = read_bytes(caller, base, usize::try_from(len)?)?;
                caller.data_mut().output.extend_from_slice(&bytes);
                total += len as i64;
            }
            total
        }
        "SYS_read" => {
            if arg(0) != 0 {
                return Ok(-EINVAL);
            }
            if let Some(r) = caller.data_mut().interrupted_by_alarm(true) {
                return Ok(r);
            }
            let want = usize::try_from(arg(2))?;
            let h = caller.data_mut();
            let n = want.min(h.stdin.len());
            let bytes: Vec<u8> = h.stdin.drain(..n).collect();
            write_bytes(caller, uarg(1), &bytes)?;
            n as i64
        }
        "SYS_nanosleep" | "SYS_clock_nanosleep" => {
            caller.data_mut().interrupted_by_alarm(false).unwrap_or(0)
        }
        "SYS_setitimer" => {
            // struct itimerval { it_interval, it_value }, each a 16-byte timeval.
            let new = uarg(1);
            let armed = new != 0 && (read_u64(caller, new + 16)? != 0 || read_u64(caller, new + 24)? != 0);
            caller.data_mut().alarm_armed = armed;
            if uarg(2) != 0 {
                write_bytes(caller, uarg(2), &[0_u8; 32])?;
            }
            0
        }
        "SYS_exit" | "SYS_exit_group" => {
            caller.data_mut().exit = Some(arg(0) as i32);
            return Err(Error::msg("exit"));
        }
        "SYS_set_tid_address" | "SYS_getpid" | "SYS_gettid" => 1,
        "SYS_getppid" => {
            // Probe used by the tests: report libc's handler depth as the kernel sees it.
            let kb = caller.data().kb;
            let depth = read_u32(caller, kb + KB_SIG_DEPTH)?;
            let line = format!("[kernel sees sig_depth={depth}]\n");
            caller.data_mut().output.extend_from_slice(line.as_bytes());
            0
        }
        "SYS_getuid" | "SYS_geteuid" | "SYS_getgid" | "SYS_getegid" => 0,
        "SYS_ioctl" => -ENOTTY,
        "SYS_futex" => {
            // FUTEX_WAIT (op & 0x7f == 0) is non-restartable on Linux and returns -EINTR on
            // signal interruption; FUTEX_WAKE and other ops complete immediately.
            if (arg(1) & 0x7f) == 0 {
                caller.data_mut().interrupted_by_alarm(false).unwrap_or(0)
            } else {
                0
            }
        }
        "SYS_brk" => -ENOMEM,
        "SYS_mmap" => {
            let len = (uarg(1) + PAGE - 1) & !(PAGE - 1);
            let h = caller.data_mut();
            if h.mmap_next + len > h.mmap_end {
                -ENOMEM
            } else {
                let addr = h.mmap_next;
                h.mmap_next += len;
                addr as i64
            }
        }
        "SYS_munmap" | "SYS_mprotect" | "SYS_madvise" => 0,
        "SYS_rt_sigaction" => {
            let sig = arg(0) as u32;
            if !(1..=64).contains(&sig) || arg(3) != 8 {
                return Ok(-EINVAL);
            }
            let old = caller.data().actions[sig as usize];
            if uarg(1) != 0 {
                if sig == SIGKILL || sig == SIGSTOP {
                    return Ok(-EINVAL);
                }
                // struct k_sigaction { handler, flags, restorer, mask }
                let new = Action {
                    handler: read_u64(caller, uarg(1))?,
                    flags: read_u64(caller, uarg(1) + 8)?,
                    mask: read_u64(caller, uarg(1) + 24)?,
                };
                caller.data_mut().actions[sig as usize] = new;
            }
            if uarg(2) != 0 {
                write_u64(caller, uarg(2), old.handler)?;
                write_u64(caller, uarg(2) + 8, old.flags)?;
                write_u64(caller, uarg(2) + 16, 0)?;
                write_u64(caller, uarg(2) + 24, old.mask)?;
            }
            0
        }
        "SYS_rt_sigprocmask" => {
            let old = caller.data().blocked;
            if uarg(1) != 0 {
                let set = read_u64(caller, uarg(1))?;
                let h = caller.data_mut();
                match arg(0) {
                    0 => h.blocked |= set,
                    1 => h.blocked &= !set,
                    2 => h.blocked = set,
                    _ => return Ok(-EINVAL),
                }
                h.blocked &= !UNBLOCKABLE;
            }
            if uarg(2) != 0 {
                write_u64(caller, uarg(2), old)?;
            }
            0
        }
        "SYS_rt_sigpending" => {
            let v = caller.data().pending & caller.data().blocked;
            write_u64(caller, uarg(0), v)?;
            0
        }
        "SYS_rt_sigsuspend" => {
            let temp = read_u64(caller, uarg(0))? & !UNBLOCKABLE;
            let h = caller.data_mut();
            let original = h.blocked;
            h.blocked = temp;
            if h.deliverable() == 0 && h.default_actions().is_none() {
                return Err(Error::msg("rt_sigsuspend would block forever in the test host"));
            }
            // The handler runs with the temporary mask; the frame saves the original one.
            h.suspend_saved = Some(original);
            -EINTR
        }
        "SYS_kill" | "SYS_tkill" | "SYS_tgkill" => {
            let sig = if name == "SYS_tgkill" { arg(2) } else { arg(1) } as u32;
            if sig > 64 {
                return Ok(-EINVAL);
            }
            if sig != 0 {
                let code = if name == "SYS_kill" { SI_USER } else { SI_TKILL };
                caller.data_mut().raise(sig, code);
            }
            0
        }
        "SYS_sigaltstack" => {
            let sp_global = caller.data().stack_pointer.expect("stack pointer export");
            let sp = sp_global.get(&mut *caller).i64().unwrap_or(0) as u64;
            let old = caller.data().alt;
            let on = caller.data().on_alt_stack(sp);
            if uarg(1) != 0 {
                write_u64(caller, uarg(1), old.sp)?;
                let flags = if old.flags & SS_DISABLE != 0 {
                    SS_DISABLE
                } else if on {
                    SS_ONSTACK
                } else {
                    0
                };
                write_u32(caller, uarg(1) + 8, flags as u32)?;
                write_u64(caller, uarg(1) + 16, old.size)?;
            }
            if uarg(0) != 0 {
                if on {
                    return Ok(-EPERM);
                }
                let new = AltStack {
                    sp: read_u64(caller, uarg(0))?,
                    flags: read_u32(caller, uarg(0) + 8)? as i32,
                    size: read_u64(caller, uarg(0) + 16)?,
                };
                if new.flags & SS_DISABLE == 0 && new.size < 2048 {
                    return Ok(-ENOMEM);
                }
                caller.data_mut().alt = new;
            }
            0
        }
        "SYS_fcntl" => {
            // F_GETFD (1) takes no third argument in callers; musl reads it via va_arg.
            // With page 0 poisoned (0xAA), an old compiler passing a null va_list would
            // pass a non-zero poisoned value here instead of 0.
            if arg(1) == 1 {
                if uarg(2) == 0 { 0 } else { -14 }
            } else {
                -ENOSYS
            }
        }
        "SYS_sigdeliver" => return Host::sigdeliver(caller, uarg(0)),
        "SYS_rt_sigreturn" => return Host::rt_sigreturn(caller, uarg(0)),
        "SYS__syscall" => match GENERIC.iter().find(|(nr, _)| *nr == arg(0)) {
            Some((_, name)) => return syscall(caller, name, a.get(1..).unwrap_or(&[])),
            None => -ENOSYS,
        },
        _ => -ENOSYS,
    })
}

/// What the kernel does when a syscall returns: default actions take effect, and
/// `signal_pending` is published while the thread is not in a fork unwind or rewind.
fn syscall_exit(caller: &mut Caller<'_, Host>) -> Result<()> {
    if let Some(status) = caller.data_mut().default_actions() {
        caller.data_mut().exit = Some(status);
        return Err(Error::msg("killed by signal"));
    }
    let kb = caller.data().kb;
    let running = read_u32(caller, kb + KB_STATE)? == 0;
    let flag = u32::from(running && caller.data().deliverable() != 0);
    write_u32(caller, kb + KB_SIGNAL_PENDING, flag)
}

fn val_i64(v: &Val) -> i64 {
    match v {
        Val::I32(x) => i64::from(*x),
        Val::I64(x) => *x,
        _ => 0,
    }
}

/// Run a statically linked program to completion, with `stdin` available on descriptor 0.
pub fn run(wasm: &[u8], stdin: &[u8]) -> Result<Outcome> {
    let mut cfg = Config::new();
    cfg.wasm_memory64(true);
    cfg.wasm_threads(true);
    cfg.wasm_tail_call(true);
    cfg.wasm_function_references(true);
    cfg.wasm_gc(true);
    cfg.wasm_exceptions(true);
    let engine = Engine::new(&cfg)?;
    let module = Module::new(&engine, wasm)?;

    let mut image_pages = 0;
    for import in module.imports() {
        if let ExternType::Memory(m) = import.ty() {
            image_pages = m.minimum();
        }
    }
    // Layout: the image, one page for the kernel block, then room for mmap.
    let kb = image_pages * PAGE;
    let mmap_start = kb + PAGE;
    let total_pages = image_pages + 1 + 64;

    let mut store = Store::new(
        &engine,
        Host {
            memory: None,
            stack_pointer: None,
            kb,
            actions: [Action::default(); 65],
            blocked: 0,
            pending: 0,
            codes: [0; 65],
            suspend_saved: None,
            alt: AltStack { sp: 0, size: 0, flags: SS_DISABLE },
            alarm_armed: false,
            stdin: stdin.to_vec(),
            output: Vec::new(),
            exit: None,
            mmap_next: mmap_start,
            mmap_end: total_pages * PAGE,
        },
    );
    let memory = Memory::new(&mut store, MemoryType::new64(total_pages, None))?;
    // Poison page 0 so any load from the null page reads 0xAA instead of zero (M3-10).
    memory.write(&mut store, 0, &vec![0xAA_u8; PAGE as usize])?;
    store.data_mut().memory = Some(memory);
    let kb_global = Global::new(
        &mut store,
        GlobalType::new(ValType::I64, Mutability::Var),
        Val::I64(kb as i64),
    )?;

    let mut linker: Linker<Host> = Linker::new(&engine);
    linker.define(&store, "submilli", "memory", memory)?;
    linker.define(&store, "submilli", "__kernel_block", kb_global)?;
    for import in module.imports() {
        let ExternType::Func(ty) = import.ty() else {
            continue;
        };
        // The gates postlink puts on indirect calls (docs/abi.md section 12.1) import a
        // bridge to RV64 code for each signature. Nothing here has such code to call.
        if import.module() == "submilli" && import.name().starts_with("dyncall_") {
            linker.func_new("submilli", import.name(), ty, |_caller, _params, _results| {
                Err(Error::msg("call through a function pointer at or above DYN_BASE"))
            })?;
            continue;
        }
        if import.module() != "linux" {
            continue;
        }
        let name = import.name().to_string();
        linker.func_new("linux", import.name(), ty, move |mut caller, params, results| {
            let args: Vec<i64> = params.iter().map(val_i64).collect();
            let r = syscall(&mut caller, &name, &args)?;
            syscall_exit(&mut caller)?;
            results[0] = Val::I64(r);
            Ok(())
        })?;
    }

    let instance = linker.instantiate(&mut store, &module)?;
    let sp_global = instance
        .get_global(&mut store, "__stack_pointer")
        .ok_or_else(|| Error::msg("no __stack_pointer export"))?;
    store.data_mut().stack_pointer = Some(sp_global);

    // The argument block of docs/abi.md section 4, below the top of the linked stack.
    let stack_top = sp_global.get(&mut store).i64().unwrap_or(0) as u64;
    let strings = stack_top - 64;
    memory.write(&mut store, usize::try_from(strings)?, b"sigtest\0")?;
    let random = strings + 16;
    let words: [u64; 10] = [
        1,       // argc
        strings, // argv[0]
        0,       // argv end
        0,       // envp end
        6,       // AT_PAGESZ
        PAGE,
        25, // AT_RANDOM
        random,
        0, // AT_NULL
        0,
    ];
    let sp = (strings - (words.len() as u64) * 8) & !15;
    for (i, w) in words.iter().enumerate() {
        memory.write(&mut store, usize::try_from(sp)? + i * 8, &w.to_le_bytes())?;
    }
    sp_global.set(&mut store, Val::I64(sp as i64))?;

    let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
    let result = start.call(&mut store, ());
    let status = match (store.data().exit, result) {
        (Some(status), _) => status,
        (None, Ok(())) => 0,
        (None, Err(e)) => return Err(e),
    };
    Ok(Outcome {
        output: String::from_utf8_lossy(&store.data().output).into_owned(),
        status,
    })
}
