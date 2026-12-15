//! Raising the priority of the threads a client's message waits on (the inbound threads and, in
//! terminate mode, the door's loop), so the door's added latency holds when it shares a machine
//! with busy game servers (RELEASE-GATE.md section 6.C; docs/FRONTDOOR.md, "The door under machine
//! load").
//!
//! This module holds the crate's one `unsafe` call, in one function, by the conductor's decision:
//! the rest of the crate stays free of `unsafe` (the crate root denies it, and `main.rs` forbids it).
//!
//! - macOS: `pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0)`, the class the system
//!   gives a program's own interface thread. Any program may ask it for its own threads.
//! - Linux: `setpriority(PRIO_PROCESS, 0, -10)`, which under NPTL sets the nice value of the
//!   calling thread only. No real-time class. A negative nice needs `CAP_SYS_NICE` or a raised
//!   `RLIMIT_NICE`; without either it is refused and the thread runs on unchanged.
//! - Anywhere else: not raised.
//!
//! It never fails the door: the caller logs the answer and carries on.

/// The nice value asked for on Linux. -10 is well ahead of the default 0 of the game servers'
/// threads, and short of -20, so a root shell can still be scheduled ahead of the door.
#[cfg(target_os = "linux")]
const LINUX_NICE: i32 = -10;

/// Raises the calling thread's scheduling priority. `Ok` names what was set; `Err` says why it
/// was not (not permitted, or not supported here).
#[allow(unsafe_code)] // the crate's one unsafe call: a libc call that changes only this thread's priority
pub(crate) fn raise_this_thread() -> Result<&'static str, String> {
    #[cfg(target_os = "macos")]
    {
        /// `QOS_CLASS_USER_INTERACTIVE` in `<sys/qos.h>`.
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        unsafe extern "C" {
            /// `<pthread/qos.h>`: returns 0, or an errno value (it does not set errno).
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        // SAFETY: the call takes two integers by value and touches no memory of ours; it changes
        // only the calling thread's QoS class. A class it does not accept is returned as an error
        // value, which is handled below.
        let rc = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
        if rc == 0 {
            Ok("macOS QoS class USER_INTERACTIVE")
        } else {
            Err(format!("pthread_set_qos_class_self_np: {}", std::io::Error::from_raw_os_error(rc)))
        }
    }
    #[cfg(target_os = "linux")]
    {
        /// `PRIO_PROCESS` in `<sys/resource.h>`.
        const PRIO_PROCESS: i32 = 0;
        unsafe extern "C" {
            /// `<sys/resource.h>`: returns 0, or -1 with errno set.
            fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        }
        // SAFETY: the call takes three integers by value and touches no memory of ours; with
        // `who` 0 it changes only the calling thread's nice value. A refusal comes back as -1
        // with errno set, which is handled below.
        let rc = unsafe { setpriority(PRIO_PROCESS, 0, LINUX_NICE) };
        if rc == 0 {
            Ok("Linux nice -10 on this thread")
        } else {
            Err(format!("setpriority to nice {LINUX_NICE}: {}", std::io::Error::last_os_error()))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("not supported on this system".into())
    }
}

/// Raises the calling thread when `on`, and prints one line saying what happened, naming the
/// thread. When not permitted it says so and the thread runs on at its usual priority.
pub(crate) fn raise_and_log(on: bool) {
    let name = std::thread::current().name().unwrap_or("unnamed").to_string();
    if !on {
        println!("KNOX FRONTDOOR | thread priority: {name}: left as is (--no-raise-priority)");
        return;
    }
    match raise_this_thread() {
        Ok(what) => println!("KNOX FRONTDOOR | thread priority: {name}: raised ({what})"),
        Err(why) => println!("KNOX FRONTDOOR | thread priority: {name}: not raised, runs at its usual priority ({why})"),
    }
}
