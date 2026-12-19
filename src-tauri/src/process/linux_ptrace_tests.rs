use super::*;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MAP_SIZE: usize = 0x20000;
const SPIN: usize = 0x10;
const FAULT: usize = 0x20;
const SCRATCH: usize = 0x30;
const COUNTER: usize = 0x1000;

static COUNTER_ADDRESS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_signal(_: libc::c_int) {
    let counter = COUNTER_ADDRESS.load(Ordering::Relaxed) as *const AtomicU32;
    unsafe { (*counter).fetch_add(1, Ordering::SeqCst) };
}

/// A child that spins in its own code with its stack below 4 GiB, like
/// the 32-bit code of the game, and counts every `SIGUSR1` it handles.
struct Target {
    pid: i32,
    base: usize,
}

impl Target {
    fn spawn() -> Self {
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                MAP_SIZE,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_32BIT,
                -1,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);
        let base = base as usize;

        // mov ecx, 4000000; loop $; ret
        let function = [0xB9, 0x00, 0x09, 0x3D, 0x00, 0xE2, 0xFE, 0xC3];
        let spin = [0xEB, 0xFE]; // jmp $
        let fault = [0x0F, 0x0B]; // ud2
        unsafe {
            std::ptr::copy_nonoverlapping(function.as_ptr(), base as *mut u8, function.len());
            std::ptr::copy_nonoverlapping(spin.as_ptr(), (base + SPIN) as *mut u8, spin.len());
            std::ptr::copy_nonoverlapping(fault.as_ptr(), (base + FAULT) as *mut u8, fault.len());
        }

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            COUNTER_ADDRESS.store(base + COUNTER, Ordering::Relaxed);
            unsafe {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                libc::signal(
                    libc::SIGUSR1,
                    count_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
                );
                std::arch::asm!(
                    "mov rsp, {stack}",
                    "jmp {spin}",
                    stack = in(reg) base + MAP_SIZE - 0x100,
                    spin = in(reg) base + SPIN,
                    options(noreturn)
                );
            }
        }
        let target = Self { pid, base };
        wait_until("target runs its own code", || {
            call_remote(pid as u32, base, 0).is_ok()
        });
        target
    }

    fn signals(&self) -> u32 {
        let counter = (self.base + COUNTER) as *const AtomicU32;
        unsafe { (*counter).load(Ordering::SeqCst) }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
            libc::waitpid(self.pid, std::ptr::null_mut(), 0);
            libc::munmap(self.base as *mut _, MAP_SIZE);
        }
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(2), "timeout: {what}");
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Wine wakes a thread with `SIGUSR1` to run `CreateRemoteThread` of
/// another program. Without the signal, that program waits forever.
#[test]
fn remote_call_keeps_signals_of_the_target() {
    let target = Target::spawn();
    let pid = target.pid;
    for sent in 1..=50 {
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_micros(40 * sent as u64));
            unsafe { libc::kill(pid, libc::SIGUSR1) };
        });
        let result = call_remote(pid as u32, target.base, 0);
        sender.join().unwrap();
        assert!(result.is_ok(), "signal {sent}: {result:?}");
        wait_until("target handles the signal", || target.signals() == sent);
    }
}

/// A signal sent right before the attach can arrive before its `SIGSTOP`.
#[test]
fn attach_keeps_signals_of_the_target() {
    let target = Target::spawn();
    for sent in 1..=200 {
        unsafe { libc::kill(target.pid, libc::SIGUSR1) };
        poke_write(target.pid as u32, target.base + SCRATCH, &[0]).unwrap();
        wait_until("target handles the signal", || target.signals() == sent);
    }
}

/// A fault in the called code runs again on every continue, so it ends the
/// call instead of being held back.
#[test]
fn remote_call_ends_on_a_fault() {
    let target = Target::spawn();
    let fault = target.base + FAULT;
    let (done, result) = std::sync::mpsc::channel();
    let pid = target.pid as u32;
    std::thread::spawn(move || done.send(call_remote(pid, fault, 0)));
    let result = result.recv_timeout(Duration::from_secs(2));
    assert!(matches!(result, Ok(Err(_))), "{result:?}");
}
