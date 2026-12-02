// SPDX-License-Identifier: Apache-2.0

//! The native renderer starts V8 and its threads before applying the process-wide
//! filter. No authored module has been parsed or evaluated at that point.
use std::io;

#[cfg(target_os = "linux")]
pub(super) fn install() -> io::Result<()> {
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule,
    };
    // The isolates use anonymous memory, thread synchronization, clocks and
    // their inherited private pipes. New files, sockets, processes and kernel
    // interfaces such as io_uring are outside this allowlist.
    let syscalls = [
        libc::SYS_close,
        libc::SYS_mprotect,
        libc::SYS_pkey_mprotect,
        libc::SYS_munmap,
        libc::SYS_madvise,
        libc::SYS_mremap,
        libc::SYS_brk,
        libc::SYS_futex,
        libc::SYS_sched_yield,
        libc::SYS_clock_gettime,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_getrandom,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigprocmask,
        libc::SYS_sigaltstack,
        libc::SYS_restart_syscall,
        libc::SYS_exit_group,
        libc::SYS_exit,
    ];
    let mut rules = syscalls
        .into_iter()
        .map(|nr| (nr, Vec::new()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let equal = |arg, value| -> io::Result<SeccompRule> {
        let condition =
            SeccompCondition::new(arg, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, value)
                .map_err(io::Error::other)?;
        SeccompRule::new(vec![condition]).map_err(io::Error::other)
    };
    rules.insert(libc::SYS_read, vec![equal(0, 0)?]);
    for syscall in [libc::SYS_write, libc::SYS_writev] {
        rules.insert(syscall, vec![equal(0, 1)?, equal(0, 2)?]);
    }
    // fd -1 limits mmap to anonymous mappings.
    rules.insert(libc::SYS_mmap, vec![equal(4, u32::MAX.into())?]);
    let arch = std::env::consts::ARCH
        .try_into()
        .map_err(io::Error::other)?;
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
        arch,
    )
    .map_err(io::Error::other)?;
    let program: BpfProgram = filter.try_into().map_err(io::Error::other)?;
    for (resource, max) in [
        (libc::RLIMIT_DATA, 1536 * 1024 * 1024),
        (libc::RLIMIT_CORE, 0),
    ] {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit writes the limits into this local struct.
        #[allow(unsafe_code)]
        if unsafe { libc::getrlimit(resource, &mut limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        limit.rlim_cur = limit.rlim_cur.min(max);
        limit.rlim_max = limit.rlim_max.min(max);
        // SAFETY: the limit points to initialized data for the duration of the syscall.
        #[allow(unsafe_code)]
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    seccompiler::apply_filter_all_threads(&program).map_err(io::Error::other)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn install() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "standalone MDX requires the Linux renderer sandbox",
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{fs::File, net::UdpSocket, process::Command};

    #[test]
    fn renderer_os_policy_denies_native_file_socket_and_process_access() {
        // seccomp is irreversible and TSYNC affects the entire process. Install
        // it in a disposable test executable with the same filter as the child.
        const PROBE: &str = "ATOMIC_TEST_RENDERER_OS_PROBE";
        if std::env::var_os(PROBE).is_none() {
            let out = Command::new(std::env::current_exe().expect("current test executable"))
                .args(["--exact", "renderer_child::confinement::tests::renderer_os_policy_denies_native_file_socket_and_process_access", "--nocapture"])
                .env(PROBE, "1")
                .output()
                .expect("run OS confinement probe");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                String::from_utf8(out.stdout)
                    .expect("probe stdout is UTF-8")
                    .contains("renderer OS probe passed")
            );
            return;
        }
        File::open("/dev/null").expect("baseline read access");
        File::options()
            .write(true)
            .open("/dev/null")
            .expect("baseline write access");
        UdpSocket::bind("127.0.0.1:0").expect("baseline socket access");
        assert!(
            Command::new("/bin/true")
                .status()
                .expect("baseline process spawn")
                .success()
        );
        let (installed, ready) = std::sync::mpsc::channel();
        let sibling = std::thread::spawn(move || {
            ready.recv().expect("wait for seccomp install");
            File::open("/dev/null")
                .expect_err("sibling open denied")
                .raw_os_error()
        });
        super::install().expect("install production renderer filter");
        installed.send(()).expect("signal sibling thread");
        assert_eq!(
            sibling.join().expect("join sibling thread"),
            Some(libc::EPERM)
        );
        let denied =
            |error: std::io::Error| assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{error}");
        denied(File::open("/dev/null").expect_err("read denied"));
        denied(
            File::options()
                .write(true)
                .open("/dev/null")
                .expect_err("write denied"),
        );
        denied(UdpSocket::bind("127.0.0.1:0").expect_err("socket denied"));
        denied(Command::new("/bin/true").status().expect_err("exec denied"));
        println!("renderer OS probe passed");
    }
}
