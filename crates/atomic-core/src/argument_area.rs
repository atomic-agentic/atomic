// SPDX-License-Identifier: Apache-2.0

//! Keeping the environment atomic was started with out of the argument area
//! other processes can read, on macOS.
//!
//! On macOS `sysctl` with `{CTL_KERN, KERN_PROCARGS2, pid}` gives a process
//! of the same user the argument area another process was started with:
//! its executable's path, its arguments and the strings of its environment,
//! as they are in that process's memory when asked. A command atomic runs
//! under Seatbelt can make that call: Seatbelt does not mediate it, even
//! with `kern.procargs2` named in a `(deny sysctl-read …)` rule of the
//! command's policy, and `PT_DENY_ATTACH`, which atomic's hardening sets,
//! does not stop it. So whatever credentials atomic was started with, model
//! and provider keys and tokens, could be read by a command a model or an
//! exec atom runs. Removing a variable does not take it out of the area:
//! `unsetenv` drops it from the environment's table and leaves its string
//! where it was.
//!
//! [`scrub`], the first thing atomic's `main` does there, moves the
//! environment out: each of the environment's strings that lies in the area
//! is copied to memory of atomic's own, the environment's table is pointed
//! at the copy, and the area from its last argument to the end of the last
//! of those strings is zeroed. Then atomic reads its own area back through
//! the same `sysctl`, and refuses to go on unless that span reads as zeros
//! and no variable of its environment is left anywhere after its arguments.
//! The process keeps its whole environment; a process reading its area sees
//! its executable, its arguments and the strings the kernel adds after the
//! environment, and none of the environment. From its exec until `main`
//! runs, the strings are still there.
//!
//! On Linux the same read, `/proc/<pid>/environ`, is closed by atomic being
//! non-dumpable, so there is nothing to scrub, and only the checks below are
//! built, for their tests.

use std::ops::Range;

/// What [`scrub`] moves and zeroes, found by [`plan`]: the address the
/// area starts at, the span of the area it zeroes (offsets into the area,
/// from just past the last argument), and which of the environment's
/// strings, by their place in its table, lie in the area and are moved.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    base: usize,
    span: Range<usize>,
    moved: Vec<usize>,
}

/// `KERN_PROCARGS2`'s answer split into the argument count it starts with,
/// a native `int`, and the area after it.
fn split_answer(answer: &[u8]) -> Result<(usize, &[u8]), String> {
    let (count, area) = answer
        .split_first_chunk::<4>()
        .ok_or_else(|| "the argument area is shorter than its argument count".to_owned())?;
    let argc = usize::try_from(i32::from_ne_bytes(*count))
        .map_err(|_| "the argument area gives a negative argument count".to_owned())?;
    Ok((argc, area))
}

/// Where the arguments are in `area`: the offset of the first, after the
/// executable's path and the NULs that pad it, and the offset just past the
/// NUL that ends the last of `argc`.
fn arguments(area: &[u8], argc: usize) -> Result<(usize, usize), String> {
    let path_end = area
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| "the argument area's executable path has no end".to_owned())?;
    let first = path_end
        + area[path_end..]
            .iter()
            .position(|&b| b != 0)
            .ok_or_else(|| "the argument area holds no arguments".to_owned())?;
    let mut at = first;
    for _ in 0..argc {
        let len = area
            .get(at..)
            .and_then(|rest| rest.iter().position(|&b| b == 0))
            .ok_or_else(|| "an argument runs past the end of the argument area".to_owned())?;
        at += len + 1;
    }
    Ok((first, at))
}

/// The name of `entry`, a `NAME=value` string, for a message: never its
/// value.
fn name(entry: &[u8]) -> String {
    let name = entry.split(|&b| b == b'=').next().unwrap_or(entry);
    String::from_utf8_lossy(name).into_owned()
}

/// `s` with the NUL that ends it in the area.
fn ended(s: &[u8]) -> Vec<u8> {
    [s, &[0]].concat()
}

/// What to move and zero, from the area as `KERN_PROCARGS2` gave it
/// (`area`, after its argument count `argc`), the first argument's address
/// and bytes as the process holds them (`argv0`), and each string of the
/// environment's table with its address (`entries`, in table order).
///
/// The first argument places the area in memory: it must be where the area
/// holds it. A string whose address is outside the area is memory the
/// process allocated and no other process can read through the `sysctl`,
/// and is left as it is. A string inside the area must be one of its
/// strings after the arguments, with the same bytes: anything else refuses,
/// since the span to zero is then unknown.
fn plan(
    area: &[u8],
    argc: usize,
    argv0: (usize, &[u8]),
    entries: &[(usize, Vec<u8>)],
) -> Result<Plan, String> {
    let (first, after) = arguments(area, argc)?;
    let misplaced =
        argc == 0 || area.get(first..first + argv0.1.len() + 1) != Some(&ended(argv0.1)[..]);
    if misplaced {
        return Err("atomic's first argument is not where its argument area holds it".to_owned());
    }
    let base = argv0
        .0
        .checked_sub(first)
        .ok_or_else(|| "atomic's argument area would start below address zero".to_owned())?;
    let mut end = after;
    let mut moved = Vec::new();
    for (place, (address, bytes)) in entries.iter().enumerate() {
        let Some(offset) = address.checked_sub(base).filter(|&o| o < area.len()) else {
            continue;
        };
        let foreign =
            offset < after || area.get(offset..offset + bytes.len() + 1) != Some(&ended(bytes)[..]);
        if foreign {
            return Err(format!(
                "the variable {} lies in atomic's argument area but not among its environment's strings",
                name(bytes)
            ));
        }
        end = end.max(offset + bytes.len() + 1);
        moved.push(place);
    }
    Ok(Plan {
        base,
        span: after..end,
        moved,
    })
}

/// Whether the area, as `KERN_PROCARGS2` gives it after [`scrub`] zeroed
/// `span` (`answer`), keeps none of `environment`, the `NAME=value` strings
/// the process now holds: `span` reads as zeros, and no string after the
/// arguments is one of them whole.
fn verify(answer: &[u8], span: &Range<usize>, environment: &[Vec<u8>]) -> Result<(), String> {
    let (argc, area) = split_answer(answer)?;
    let (_, after) = arguments(area, argc)?;
    if after != span.start {
        return Err("atomic's arguments moved in its argument area".to_owned());
    }
    let zeroed = area
        .get(span.clone())
        .ok_or_else(|| "atomic's argument area is shorter than the span it zeroed".to_owned())?;
    let unzeroed = zeroed.iter().any(|&b| b != 0);
    if unzeroed {
        return Err("atomic's argument area still holds what it zeroed".to_owned());
    }
    let left: Vec<String> = area[after..]
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty() && environment.iter().any(|e| e == s))
        .map(name)
        .collect();
    if !left.is_empty() {
        return Err(format!(
            "atomic's argument area still holds the variables {}",
            left.join(", ")
        ));
    }
    Ok(())
}

/// This process's argument area as `KERN_PROCARGS2` gives it to any process
/// of its user: its argument count, then the area.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn own_answer() -> Result<Vec<u8>, String> {
    let failed = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    let mut argmax: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `argmax` is valid for `size` bytes, and nothing is written.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut argmax).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(failed("read kern.argmax"));
    }
    let mut answer =
        vec![0u8; usize::try_from(argmax).map_err(|_| "kern.argmax is negative".to_owned())?];
    let mut size = answer.len();
    // SAFETY: getpid takes nothing and cannot fail.
    let pid = unsafe { libc::getpid() };
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: `answer` is valid for `size` bytes, and nothing is written.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            answer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(failed("read atomic's own argument area"));
    }
    answer.truncate(size);
    Ok(answer)
}

/// The strings of the environment's table, each with the table slot that
/// points at it.
///
/// # Safety
///
/// No other thread may change the environment meanwhile.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
unsafe fn table() -> Vec<(*mut *mut libc::c_char, Vec<u8>)> {
    let mut found = Vec::new();
    // SAFETY: the environment's table is NULL-terminated, or NULL itself,
    // and each entry a NUL-terminated string, for as long as no thread
    // changes it.
    unsafe {
        let mut slot = *libc::_NSGetEnviron();
        while !slot.is_null() && !(*slot).is_null() {
            found.push((slot, std::ffi::CStr::from_ptr(*slot).to_bytes().to_vec()));
            slot = slot.add(1);
        }
    }
    found
}

/// Move the environment this process was started with out of its argument
/// area, and check that the area no longer holds it (see the module's
/// documentation). An error says why it could not, and then the area may
/// still hold the environment: the process should not go on.
///
/// # Safety
///
/// Call it first in `main`, while the process has one thread: it rewrites
/// the environment's table, and a string read from the environment before
/// it ran reads as empty after.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub unsafe fn scrub() -> Result<(), String> {
    let before = own_answer()?;
    let (argc, area) = split_answer(&before)?;
    // SAFETY: the C runtime sets the argument count and vector before main,
    // and they last as long as the process.
    let (own_argc, argv) = unsafe { (*libc::_NSGetArgc(), *libc::_NSGetArgv()) };
    if usize::try_from(own_argc).ok() != Some(argc) || argv.is_null() {
        return Err("atomic's arguments are not the ones its argument area holds".to_owned());
    }
    // SAFETY: argv is a NULL-terminated vector, so argv[0] is a string or,
    // with no arguments, NULL.
    let argv0 = unsafe { *argv };
    if argv0.is_null() {
        return Err("atomic was started with no first argument".to_owned());
    }
    // SAFETY: argv[0] is a NUL-terminated string.
    let argv0_bytes = unsafe { std::ffi::CStr::from_ptr(argv0) }
        .to_bytes()
        .to_vec();
    // SAFETY: one thread, as the caller promises.
    let slots = unsafe { table() };
    let entries: Vec<(usize, Vec<u8>)> = slots
        .iter()
        // SAFETY: each slot holds the string it was read with.
        .map(|(slot, bytes)| (unsafe { **slot } as usize, bytes.clone()))
        .collect();
    let plan = plan(area, argc, (argv0 as usize, &argv0_bytes), &entries)?;
    for &place in &plan.moved {
        let slot = slots[place].0;
        // SAFETY: the slot points at a NUL-terminated string; strdup copies
        // it to memory the C allocator owns, which is never freed here.
        let copy = unsafe { libc::strdup(*slot) };
        if copy.is_null() {
            return Err(
                "copy atomic's environment out of its argument area: out of memory".to_owned(),
            );
        }
        // SAFETY: one thread, as the caller promises; the slot is the
        // environment table's own.
        unsafe { *slot = copy };
    }
    let len = plan.span.len();
    if len > 0 {
        let start = (plan.base + plan.span.start) as *mut libc::c_void;
        // SAFETY: the span lies inside the argument area, the top of this
        // process's main stack, which is mapped and writable, and nothing
        // points into it any more: every environment string there was
        // moved, and the arguments end where it starts.
        if unsafe { libc::memset_s(start, len, 0, len) } != 0 {
            return Err("zero atomic's environment in its argument area".to_owned());
        }
    }
    let after = own_answer()?;
    // SAFETY: one thread, as the caller promises.
    let environment: Vec<Vec<u8>> = unsafe { table() }
        .into_iter()
        .map(|(_, bytes)| bytes)
        .collect();
    verify(&after, &plan.span, &environment)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the area lies in memory in these tests.
    const BASE: usize = 0x7000;

    /// The environment's strings, each with its address.
    type Entries = Vec<(usize, Vec<u8>)>;

    /// An area as the kernel lays it out: the executable's path and its
    /// padding, the arguments, the environment, then the strings the kernel
    /// adds; with each environment string's address.
    fn laid_out(env: &[&str]) -> (Vec<u8>, usize, Entries) {
        let mut area = b"/usr/local/bin/atomic\0\0\0\0".to_vec();
        let argv0 = area.len();
        area.extend_from_slice(b"atomic\0run\0look\0");
        let mut entries = Vec::new();
        for e in env {
            entries.push((BASE + area.len(), e.as_bytes().to_vec()));
            area.extend_from_slice(e.as_bytes());
            area.push(0);
        }
        area.extend_from_slice(b"executable_path=/usr/local/bin/atomic\0ptr_munge=\0\0\0");
        (area, argv0, entries)
    }

    /// `area` with `span` zeroed, behind its argument count, as the
    /// `sysctl` answers after a scrub.
    fn answer(area: &[u8], span: &Range<usize>) -> Vec<u8> {
        let mut area = area.to_vec();
        area[span.clone()].fill(0);
        [&3i32.to_ne_bytes()[..], &area].concat()
    }

    fn environment(env: &[&str]) -> Vec<Vec<u8>> {
        env.iter().map(|e| e.as_bytes().to_vec()).collect()
    }

    #[test]
    fn the_plan_zeroes_from_the_last_argument_to_the_last_variable() {
        let env = ["HOME=/Users/me", "OPENAI_API_KEY=sk-canary"];
        let (area, argv0, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &entries).expect("a plan");
        let after = argv0 + b"atomic\0run\0look\0".len();
        assert_eq!(
            plan,
            Plan {
                base: BASE,
                span: after..after + b"HOME=/Users/me\0OPENAI_API_KEY=sk-canary\0".len(),
                moved: vec![0, 1],
            }
        );
        // What the kernel adds after the environment is left.
        assert_eq!(
            &area[plan.span.end..plan.span.end + 16],
            b"executable_path="
        );
        verify(&answer(&area, &plan.span), &plan.span, &environment(&env)).expect("scrubbed");
    }

    #[test]
    fn a_variable_set_before_main_is_not_in_the_area_and_stays() {
        let (area, argv0, mut entries) = laid_out(&["HOME=/Users/me"]);
        // setenv before main put this one on the heap.
        entries.insert(0, (0x10_0000, b"TERM=xterm".to_vec()));
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &entries).expect("a plan");
        assert_eq!(plan.moved, vec![1]);
    }

    #[test]
    fn a_string_in_the_area_that_is_not_one_of_its_variables_refuses() {
        let (area, argv0, mut entries) = laid_out(&["HOME=/Users/me", "KEY=sk-canary"]);
        // Its address is in the area, a byte off its string.
        entries[1].0 += 1;
        assert_eq!(
            plan(&area, 3, (BASE + argv0, b"atomic"), &entries),
            Err(
                "the variable KEY lies in atomic's argument area but not among its environment's strings"
                    .to_owned()
            )
        );
        // One among the arguments.
        let (area, argv0, mut entries) = laid_out(&["HOME=/Users/me"]);
        entries[0].0 = BASE + argv0 + b"atomic\0".len();
        entries[0].1 = b"run".to_vec();
        assert_eq!(
            plan(&area, 3, (BASE + argv0, b"atomic"), &entries),
            Err(
                "the variable run lies in atomic's argument area but not among its environment's strings"
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_first_argument_elsewhere_than_the_area_refuses() {
        let (area, argv0, entries) = laid_out(&["HOME=/Users/me"]);
        for (argc, bytes) in [(3, &b"atomik"[..]), (3, &b"atom"[..]), (0, &b"atomic"[..])] {
            assert_eq!(
                plan(&area, argc, (BASE + argv0, bytes), &entries),
                Err("atomic's first argument is not where its argument area holds it".to_owned()),
                "{argc} {bytes:?}"
            );
        }
        assert_eq!(
            plan(&area, 3, (argv0 - 1, b"atomic"), &entries),
            Err("atomic's argument area would start below address zero".to_owned())
        );
        assert_eq!(
            plan(&area, 9, (BASE + argv0, b"atomic"), &entries),
            Err("an argument runs past the end of the argument area".to_owned())
        );
    }

    #[test]
    fn an_area_that_still_holds_a_zeroed_byte_refuses() {
        let env = ["HOME=/Users/me", "OPENAI_API_KEY=sk-canary"];
        let (area, argv0, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &entries).expect("a plan");
        // Zeroed all but the first byte of the key's name: what is left is
        // none of the variables whole, and still the key.
        let mut left = answer(&area, &plan.span);
        let key = 4 + plan.span.start + b"HOME=/Users/me\0".len();
        left[key] = b'O';
        assert_eq!(
            verify(&left, &plan.span, &environment(&env)),
            Err("atomic's argument area still holds what it zeroed".to_owned())
        );
    }

    #[test]
    fn a_variable_left_whole_after_the_arguments_refuses() {
        let env = ["HOME=/Users/me", "OPENAI_API_KEY=sk-canary"];
        let (area, argv0, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &entries).expect("a plan");
        // The key again past the span, as a variable removed before main
        // would leave it.
        let mut moved = area.clone();
        let at = plan.span.end + b"executable_path=/usr/local/bin/atomic\0".len();
        moved.splice(at..at, b"OPENAI_API_KEY=sk-canary\0".iter().copied());
        assert_eq!(
            verify(&answer(&moved, &plan.span), &plan.span, &environment(&env)),
            Err("atomic's argument area still holds the variables OPENAI_API_KEY".to_owned())
        );
    }

    #[test]
    fn an_area_whose_arguments_moved_or_shrank_refuses() {
        let env = ["HOME=/Users/me"];
        let (area, argv0, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &entries).expect("a plan");
        let mut fewer = answer(&area, &plan.span);
        fewer[..4].copy_from_slice(&2i32.to_ne_bytes());
        assert_eq!(
            verify(&fewer, &plan.span, &environment(&env)),
            Err("atomic's arguments moved in its argument area".to_owned())
        );
        let short = answer(&area, &plan.span)[..4 + plan.span.end - 1].to_vec();
        assert_eq!(
            verify(&short, &plan.span, &environment(&env)),
            Err("atomic's argument area is shorter than the span it zeroed".to_owned())
        );
        assert_eq!(
            verify(&[1, 0], &plan.span, &environment(&env)),
            Err("the argument area is shorter than its argument count".to_owned())
        );
        assert_eq!(
            verify(&(-1i32).to_ne_bytes(), &plan.span, &environment(&env)),
            Err("the argument area gives a negative argument count".to_owned())
        );
    }
}
