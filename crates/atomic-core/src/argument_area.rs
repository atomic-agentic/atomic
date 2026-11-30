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
//! at the copy, and the area from its last argument is zeroed: up to the
//! first of the strings the kernel adds after the environment (the `apple`
//! vector's), so that a string removed or replaced before `main` goes too.
//! Startup refuses if this boundary cannot be established. Then atomic reads its
//! own area back through the same `sysctl`, and refuses to go on unless that
//! span reads as zeros, nothing outside it changed, and no variable of its
//! environment is left anywhere after its arguments. The process keeps its
//! whole environment; a process reading its area sees its executable, its
//! arguments and the strings the kernel adds, and of the environment only
//! the variables in [`KEPT`]. From its exec until `main` runs, the strings
//! are still there.
//!
//! [`KEPT`] are the variables CoreFoundation reads when it is loaded, before
//! `main`, keeping a pointer to each value in the area rather than a copy,
//! and reads through that pointer from then on: zeroed, `TZ` would read as
//! empty, and the system time zone Codex gives a turn would be
//! `/etc/localtime`'s rather than the one atomic was started with. None of
//! them holds a credential, so they stay where they are, readable through
//! the `sysctl` as before. Every other string read before `main` through a
//! pointer kept then reads as empty after it.
//!
//! On Linux the same read, `/proc/<pid>/environ`, is closed by atomic being
//! non-dumpable, so there is nothing to scrub, and only the checks below are
//! built, for their tests.

use std::ops::Range;

/// The variables CoreFoundation keeps a pointer to when it is loaded (its
/// `__CFEnv` table, as Apple's builds have it, with `COMMAND_MODE`, which it
/// may add): left in the argument area, not moved and not zeroed. None is a
/// credential.
const KEPT: &[&str] = &[
    "USER",
    "TZFILE",
    "TZ",
    "NEXT_ROOT",
    "DYLD_IMAGE_SUFFIX",
    "CFProcessPath",
    "CFNETWORK_LIBRARY_PATH",
    "CFUUIDVersionNumber",
    "CFBundleDisableStringsSharing",
    "CF_CHARSET_PATH",
    "__CF_USER_TEXT_ENCODING",
    "APPLE_FRAMEWORKS_ROOT",
    "IPHONE_SIMULATOR_ROOT",
    "COMMAND_MODE",
];

/// Whether `entry`, a `NAME=value` string, is one of [`KEPT`].
fn kept(entry: &[u8]) -> bool {
    let Some(at) = entry.iter().position(|&b| b == b'=') else {
        return false;
    };
    let Ok(name) = std::str::from_utf8(&entry[..at]) else {
        return false;
    };
    KEPT.contains(&name)
}

/// What [`scrub`] moves and zeroes, found by [`plan`]: the address the
/// area starts at, the span of the area it zeroes (offsets into the area,
/// from just past the last argument to the first string the kernel adds
/// after the environment) but for the strings of [`KEPT`] in it (`kept`,
/// each with its NUL), and which of the environment's strings, by their
/// place in its table, lie in the area and are moved.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    base: usize,
    span: Range<usize>,
    kept: Vec<Range<usize>>,
    moved: Vec<usize>,
}

/// The parts of `span` outside every one of `kept`, in order.
fn to_zero(span: &Range<usize>, kept: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut kept = kept.to_vec();
    kept.sort_by_key(|k| k.start);
    let mut parts = Vec::new();
    let mut at = span.start;
    for k in kept {
        if k.start > at {
            parts.push(at..k.start.min(span.end));
        }
        at = at.max(k.end);
    }
    if at < span.end {
        parts.push(at..span.end);
    }
    parts.retain(|p| !p.is_empty());
    parts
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
/// value, and nothing of an entry that has no `=`.
fn name(entry: &[u8]) -> String {
    match entry.iter().position(|&b| b == b'=') {
        Some(at) => String::from_utf8_lossy(&entry[..at]).into_owned(),
        None => "(one with no name)".to_owned(),
    }
}

/// `s` with the NUL that ends it in the area.
fn ended(s: &[u8]) -> Vec<u8> {
    [s, &[0]].concat()
}

/// What to move and zero, from the area as `KERN_PROCARGS2` gave it
/// (`area`, after its argument count `argc`), the first argument's address
/// and bytes as the process holds them (`argv0`), the addresses in the
/// `apple` vector the kernel laid out after the environment's (`apple`),
/// and each string of the environment's table with its address (`entries`,
/// in table order).
///
/// The first argument places the area in memory: it must be where the area
/// holds it. A string whose address is outside the area is memory the
/// process allocated and no other process can read through the `sysctl`,
/// and is left as it is. A string inside the area must be one of its
/// strings after the arguments, with the same bytes. The span to zero ends
/// at the first `apple` string past the last of those (`apple[0]` itself is
/// the executable's path, at the area's start, in xnu's layout). At least
/// one kernel string must establish that end. An `apple` string between
/// the arguments and the end of the environment's strings, or one that does
/// not start a string, refuses, since what to zero is then unknown. One of
/// [`KEPT`] stays where it is.
fn plan(
    area: &[u8],
    argc: usize,
    argv0: (usize, &[u8]),
    apple: &[usize],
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
    let in_area = |address: usize| address.checked_sub(base).filter(|&o| o < area.len());
    let refuse = |bytes: &[u8]| {
        Err(format!(
            "the variable {} lies in atomic's argument area but not among its environment's strings",
            name(bytes)
        ))
    };
    // The end of the environment's strings in the area, each of which must
    // be one of its strings after the arguments.
    let mut env_end = after;
    for (address, bytes) in entries {
        let Some(offset) = in_area(*address) else {
            continue;
        };
        let foreign =
            offset < after || area.get(offset..offset + bytes.len() + 1) != Some(&ended(bytes)[..]);
        if foreign {
            return refuse(bytes);
        }
        env_end = env_end.max(offset + bytes.len() + 1);
    }
    let mut first_apple: Option<usize> = None;
    for offset in apple.iter().filter_map(|a| in_area(*a)) {
        // Before the arguments' end, as the executable's path is: not in the
        // span either way.
        if offset < after {
            continue;
        }
        let elsewhere = offset < env_end || area[offset - 1] != 0;
        if elsewhere {
            return Err(
                "the strings the kernel adds after atomic's environment are not where its \
                 argument area holds them"
                    .to_owned(),
            );
        }
        first_apple = Some(first_apple.map_or(offset, |f| f.min(offset)));
    }
    let Some(end) = first_apple else {
        return Err(
            "cannot locate the end of the original environment in atomic's argument area"
                .to_owned(),
        );
    };
    // Every string of the environment in the area ends by `env_end`, at or
    // before `end`.
    let mut moved = Vec::new();
    let mut held = Vec::new();
    for (place, (address, bytes)) in entries.iter().enumerate() {
        let Some(offset) = in_area(*address) else {
            continue;
        };
        if kept(bytes) {
            held.push(offset..offset + bytes.len() + 1);
            continue;
        }
        moved.push(place);
    }
    Ok(Plan {
        base,
        span: after..end,
        kept: held,
        moved,
    })
}

/// Whether the area, as `KERN_PROCARGS2` gives it after [`scrub`] zeroed
/// `span` but for `kept` (`after`), is the area as it gave it before
/// (`before`) with that done and nothing else, and keeps none of
/// `environment`, the `NAME=value` strings the process now holds other than
/// [`KEPT`]: `span` reads as zeros outside `kept`, every other byte is as it
/// was, and no string after the arguments is one of them whole.
fn verify(
    before: &[u8],
    after: &[u8],
    span: &Range<usize>,
    kept: &[Range<usize>],
    environment: &[Vec<u8>],
) -> Result<(), String> {
    let (argc, area) = split_answer(after)?;
    let (was_argc, was) = split_answer(before)?;
    let (_, args_end) = arguments(area, argc)?;
    if argc != was_argc || args_end != span.start {
        return Err("atomic's arguments moved in its argument area".to_owned());
    }
    if area.len() != was.len() {
        return Err("atomic's argument area changed its length".to_owned());
    }
    let zeroed = area
        .get(span.clone())
        .ok_or_else(|| "atomic's argument area is shorter than the span it zeroed".to_owned())?;
    let unzeroed = to_zero(&(0..zeroed.len()), &shifted(kept, span.start))
        .into_iter()
        .any(|part| zeroed[part].iter().any(|&b| b != 0));
    if unzeroed {
        return Err("atomic's argument area still holds what it zeroed".to_owned());
    }
    let unchanged = |part: Range<usize>| area.get(part.clone()) == was.get(part);
    let changed = !(unchanged(0..span.start)
        && unchanged(span.end..area.len())
        && kept.iter().all(|k| unchanged(k.clone())));
    if changed {
        return Err("atomic's argument area changed outside what it zeroed".to_owned());
    }
    let left: Vec<String> = area[args_end..]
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

/// `ranges`, each moved down by `by` (saturating at zero).
fn shifted(ranges: &[Range<usize>], by: usize) -> Vec<Range<usize>> {
    ranges
        .iter()
        .map(|r| r.start.saturating_sub(by)..r.end.saturating_sub(by))
        .collect()
}

/// Whether the `sysctl` answered whole: it wrote `size` bytes into a buffer
/// of `room`, which must have had room to spare, or the answer may have
/// been cut short.
fn whole(size: usize, room: usize) -> Result<(), String> {
    if size >= room {
        return Err("atomic's argument area may be longer than it could read".to_owned());
    }
    Ok(())
}

/// Whether the process has only its one thread, `threads` as the kernel
/// counts them: anything else refuses, since another thread could read the
/// environment while it is rewritten.
fn alone(threads: i32) -> Result<(), String> {
    if threads != 1 {
        return Err(format!(
            "atomic has {threads} threads where it must have one to move its environment"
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
    // SAFETY: getpid takes nothing and cannot fail.
    let pid = unsafe { libc::getpid() };
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // How much it needs, asked with no buffer.
    let mut needed: libc::size_t = 0;
    // SAFETY: with no buffer the call only writes `needed`.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut needed,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(failed("size atomic's own argument area"));
    }
    // Room to spare, so a full buffer means it was cut short.
    let mut answer = vec![0u8; needed + 4096];
    let mut size = answer.len();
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
    whole(size, answer.len())?;
    answer.truncate(size);
    Ok(answer)
}

/// How many threads this process has, as the kernel counts them.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn threads() -> Result<i32, String> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>())
        .map_err(|e| e.to_string())?;
    // SAFETY: getpid takes nothing; `info` is writable storage of `size`
    // bytes, the structure this flavor fills.
    let wrote = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if wrote != size {
        return Err(format!(
            "count atomic's threads: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: the call filled the structure, whose fields are plain numbers.
    Ok(unsafe { info.assume_init() }.pti_threadnum)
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

/// The addresses in the `apple` vector, from the vectors the kernel laid out
/// on the stack: `argv`, its NULL, the environment's vector as the kernel
/// made it, its NULL, then `apple` and its NULL. The environment's vector
/// may since have had entries removed in place, each leaving one more NULL
/// before `apple`: at most `bound` NULLs are passed over, and at most
/// `bound` addresses taken; none found within them is an empty list.
///
/// # Safety
///
/// `argv` is the vector the kernel gave the process, `argc` long.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
unsafe fn apple(argv: *mut *mut libc::c_char, argc: usize, bound: usize) -> Vec<usize> {
    let mut found = Vec::new();
    // SAFETY: the kernel's vectors follow `argv` on the stack, each ended by
    // a NULL, `apple` last and never empty.
    unsafe {
        let mut slot = argv.add(argc + 1);
        while !(*slot).is_null() {
            slot = slot.add(1);
        }
        let mut nulls = 0;
        while (*slot).is_null() && nulls < bound {
            slot = slot.add(1);
            nulls += 1;
        }
        while !(*slot).is_null() && found.len() < bound {
            found.push(*slot as usize);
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
/// Call it first in `main`, while the process has one thread (it refuses
/// when it counts more): it rewrites the environment's table, and a string
/// read from the environment before it ran reads as empty after, but for
/// those of [`KEPT`].
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub unsafe fn scrub() -> Result<(), String> {
    alone(threads()?)?;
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
    // SAFETY: argv is the kernel's, argc long. The search is bounded;
    // plan refuses startup if it cannot establish the end of the environment.
    let apple = unsafe { apple(argv, argc, slots.len() + 64) };
    let entries: Vec<(usize, Vec<u8>)> = slots
        .iter()
        // SAFETY: each slot holds the string it was read with.
        .map(|(slot, bytes)| (unsafe { **slot } as usize, bytes.clone()))
        .collect();
    let plan = plan(area, argc, (argv0 as usize, &argv0_bytes), &apple, &entries)?;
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
    for part in to_zero(&plan.span, &plan.kept) {
        let len = part.len();
        let start = (plan.base + part.start) as *mut libc::c_void;
        // SAFETY: the part lies inside the argument area, the top of this
        // process's main stack, which is mapped and writable, and nothing
        // points into it any more: every environment string there was
        // moved, the arguments end where the span starts, it ends at or
        // before the first of the strings the kernel adds after the
        // environment, and the strings of `KEPT`, which stay pointed at, are
        // left out of it.
        if unsafe { libc::memset_s(start, len, 0, len) } != 0 {
            return Err("zero atomic's environment in its argument area".to_owned());
        }
    }
    let after = own_answer()?;
    // SAFETY: one thread, as the caller promises.
    let environment: Vec<Vec<u8>> = unsafe { table() }
        .into_iter()
        .map(|(_, bytes)| bytes)
        .filter(|bytes| !kept(bytes))
        .collect();
    verify(&before, &after, &plan.span, &plan.kept, &environment)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the area lies in memory in these tests.
    const BASE: usize = 0x7000;

    /// The environment's strings, each with its address.
    type Entries = Vec<(usize, Vec<u8>)>;

    /// The strings the kernel adds after the environment.
    const APPLE: &[u8] = b"executable_path=/usr/local/bin/atomic\0ptr_munge=\0\0\0";

    /// An area as xnu's `exec_copyout_strings` lays it out and
    /// `KERN_PROCARGS2` gives it after the argument count: the executable's
    /// path, NULs to a pointer's alignment, the arguments, the environment,
    /// then the strings the kernel adds; with the first argument's offset,
    /// the `apple` vector's addresses (`apple[0]` the executable's path, as
    /// xnu has it, the rest those strings) and each environment string's
    /// address.
    fn laid_out(env: &[&str]) -> (Vec<u8>, usize, Vec<usize>, Entries) {
        let mut area = b"/usr/local/bin/atomic\0".to_vec();
        while !area.len().is_multiple_of(8) {
            area.push(0);
        }
        let argv0 = area.len();
        area.extend_from_slice(b"atomic\0run\0look\0");
        let mut entries = Vec::new();
        for e in env {
            entries.push((BASE + area.len(), e.as_bytes().to_vec()));
            area.extend_from_slice(e.as_bytes());
            area.push(0);
        }
        let mut apple = vec![BASE];
        for s in APPLE.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            apple.push(BASE + area.len());
            area.extend_from_slice(s);
            area.push(0);
        }
        area.extend_from_slice(b"\0\0");
        (area, argv0, apple, entries)
    }

    /// `area` behind its argument count, as the `sysctl` answers.
    fn answer(area: &[u8]) -> Vec<u8> {
        [&3i32.to_ne_bytes()[..], area].concat()
    }

    /// `area` scrubbed by `plan`, as the `sysctl` answers after [`scrub`].
    fn scrubbed(area: &[u8], plan: &Plan) -> Vec<u8> {
        let mut area = area.to_vec();
        for part in to_zero(&plan.span, &plan.kept) {
            area[part].fill(0);
        }
        answer(&area)
    }

    /// The environment a process holds after [`scrub`], but for [`KEPT`].
    fn environment(env: &[&str]) -> Vec<Vec<u8>> {
        env.iter()
            .map(|e| e.as_bytes().to_vec())
            .filter(|e| !kept(e))
            .collect()
    }

    #[test]
    fn the_plan_zeroes_from_the_last_argument_to_the_kernels_own_strings() {
        let env = ["HOME=/Users/me", "OPENAI_API_KEY=sk-canary"];
        let (area, argv0, apple, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        let after = argv0 + b"atomic\0run\0look\0".len();
        assert_eq!(
            plan,
            Plan {
                base: BASE,
                span: after..apple[1] - BASE,
                kept: Vec::new(),
                moved: vec![0, 1],
            }
        );
        // What the kernel adds after the environment is left.
        assert_eq!(
            &area[plan.span.end..],
            b"executable_path=/usr/local/bin/atomic\0ptr_munge=\0\0\0"
        );
        verify(
            &answer(&area),
            &scrubbed(&area, &plan),
            &plan.span,
            &plan.kept,
            &environment(&env),
        )
        .expect("scrubbed");
    }

    #[test]
    fn a_string_removed_or_replaced_before_main_is_zeroed_too() {
        let env = [
            "DYLD_INSERT_LIBRARIES=x",
            "HOME=/Users/me",
            "SECRET=sk-canary",
        ];
        let (area, argv0, apple, mut entries) = laid_out(&env);
        // dyld removed the first, and a constructor's setenv replaced the
        // last with a copy on the heap: the table no longer names either.
        entries.remove(0);
        entries[1] = (0x10_0000, b"SECRET=rotated".to_vec());
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        assert_eq!(plan.moved, vec![0]);
        let after = scrubbed(&area, &plan);
        assert!(
            after[4 + plan.span.start..4 + plan.span.end]
                .iter()
                .all(|&b| b == 0),
            "{:?}",
            String::from_utf8_lossy(&after)
        );
        verify(
            &answer(&area),
            &after,
            &plan.span,
            &plan.kept,
            &environment(&["HOME=/Users/me", "SECRET=rotated"]),
        )
        .expect("scrubbed");
    }

    #[test]
    fn what_corefoundation_points_at_stays_and_the_rest_is_zeroed() {
        let env = [
            "OPENAI_API_KEY=sk-canary",
            "TZ=Pacific/Kiritimati",
            "HOME=/Users/me",
            "__CF_USER_TEXT_ENCODING=0x1F5:0x0:0x0",
            "TZX=not-kept",
        ];
        let (area, argv0, apple, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        let at = |i: usize| entries[i].0 - BASE;
        assert_eq!(plan.moved, vec![0, 2, 4]);
        assert_eq!(
            plan.kept,
            vec![
                at(1)..at(1) + env[1].len() + 1,
                at(3)..at(3) + env[3].len() + 1
            ]
        );
        assert_eq!(
            to_zero(&plan.span, &plan.kept),
            vec![plan.span.start..at(1), at(2)..at(3), at(4)..plan.span.end]
        );
        let after = scrubbed(&area, &plan);
        let strings: Vec<&[u8]> = after[4..]
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(
            strings,
            vec![
                &b"/usr/local/bin/atomic"[..],
                b"atomic",
                b"run",
                b"look",
                b"TZ=Pacific/Kiritimati",
                b"__CF_USER_TEXT_ENCODING=0x1F5:0x0:0x0",
                b"executable_path=/usr/local/bin/atomic",
                b"ptr_munge=",
            ]
        );
        verify(
            &answer(&area),
            &after,
            &plan.span,
            &plan.kept,
            &environment(&env),
        )
        .expect("scrubbed");
        // A byte left between two kept strings is still refused.
        let mut left = after.clone();
        left[4 + at(2)] = b'H';
        assert_eq!(
            verify(
                &answer(&area),
                &left,
                &plan.span,
                &plan.kept,
                &environment(&env)
            ),
            Err("atomic's argument area still holds what it zeroed".to_owned())
        );
    }

    #[test]
    fn only_a_kept_name_whole_is_kept() {
        for (entry, is) in [
            (&b"TZ=UTC"[..], true),
            (b"TZ=", true),
            (b"USER=me", true),
            (b"TZX=UTC", false),
            (b"XTZ=UTC", false),
            (b"tz=UTC", false),
            (b"TZ", false),
            (b"OPENAI_API_KEY=TZ=UTC", false),
        ] {
            assert_eq!(kept(entry), is, "{}", String::from_utf8_lossy(entry));
        }
    }

    #[test]
    fn a_variable_set_before_main_is_not_in_the_area_and_stays() {
        let (area, argv0, apple, mut entries) = laid_out(&["HOME=/Users/me"]);
        // setenv before main put this one on the heap.
        entries.insert(0, (0x10_0000, b"TERM=xterm".to_vec()));
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        assert_eq!(plan.moved, vec![1]);
    }

    #[test]
    fn a_string_in_the_area_that_is_not_one_of_its_variables_refuses() {
        let refused = |n: &str| {
            Err(format!(
                "the variable {n} lies in atomic's argument area but not among its environment's strings"
            ))
        };
        let (area, argv0, apple, mut entries) = laid_out(&["HOME=/Users/me", "KEY=sk-canary"]);
        // Its address is in the area, a byte off its string.
        entries[1].0 += 1;
        assert_eq!(
            plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries),
            refused("KEY")
        );
        // One among the arguments.
        let (area, argv0, apple, mut entries) = laid_out(&["HOME=/Users/me"]);
        entries[0].0 = BASE + argv0 + b"atomic\0".len();
        entries[0].1 = b"run".to_vec();
        assert_eq!(
            plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries),
            refused("(one with no name)")
        );
        // One among the strings the kernel adds: they then lie among the
        // environment's.
        let (area, argv0, apple, mut entries) = laid_out(&["HOME=/Users/me"]);
        entries[0] = (apple[1], b"executable_path=/usr/local/bin/atomic".to_vec());
        assert_eq!(
            plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries),
            Err(
                "the strings the kernel adds after atomic's environment are not where its \
                 argument area holds them"
                    .to_owned()
            )
        );
    }

    #[test]
    fn the_kernels_strings_among_the_environments_refuse() {
        let (area, argv0, apple, entries) = laid_out(&["HOME=/Users/me", "KEY=sk-canary"]);
        let elsewhere = Err(
            "the strings the kernel adds after atomic's environment are not where its argument \
             area holds them"
                .to_owned(),
        );
        for at in [
            // Inside one of them, not at a string's start.
            apple[1] + 1,
            // At one of the environment's strings.
            entries[1].0,
        ] {
            let mut moved = apple.clone();
            moved.push(at);
            assert_eq!(
                plan(&area, 3, (BASE + argv0, b"atomic"), &moved, &entries),
                elsewhere,
                "{at:#x}"
            );
        }
    }

    #[test]
    fn an_unknown_end_of_the_original_environment_refuses() {
        let env = ["HOME=/Users/me", "KEY=sk-canary"];
        let (area, argv0, apple, entries) = laid_out(&env);
        for found in [
            Vec::new(),
            // The executable's path alone, before the arguments.
            vec![apple[0]],
            // Outside the area, above and below.
            vec![BASE + area.len(), 1],
        ] {
            let error = plan(&area, 3, (BASE + argv0, b"atomic"), &found, &entries)
                .expect_err("the original environment must have a known end");
            assert!(error.contains("end of the original environment"), "{error}");
        }
    }

    #[test]
    fn a_string_removed_after_the_last_variable_goes_once_the_kernels_are_found() {
        let env = ["HOME=/Users/me", "SECRET=sk-canary"];
        let (area, argv0, apple, mut entries) = laid_out(&env);
        // The last variable was removed before main, and is not in the table.
        entries.pop();
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        assert_eq!(plan.span.end, apple[1] - BASE);
        let after = scrubbed(&area, &plan);
        assert!(
            !after.windows(b"sk-canary".len()).any(|w| w == b"sk-canary"),
            "{:?}",
            String::from_utf8_lossy(&after)
        );
    }

    #[test]
    fn a_first_argument_elsewhere_than_the_area_refuses() {
        let (area, argv0, apple, entries) = laid_out(&["HOME=/Users/me"]);
        for (argc, bytes) in [(3, &b"atomik"[..]), (3, &b"atom"[..]), (0, &b"atomic"[..])] {
            assert_eq!(
                plan(&area, argc, (BASE + argv0, bytes), &apple, &entries),
                Err("atomic's first argument is not where its argument area holds it".to_owned()),
                "{argc} {bytes:?}"
            );
        }
        assert_eq!(
            plan(&area, 3, (argv0 - 1, b"atomic"), &apple, &entries),
            Err("atomic's argument area would start below address zero".to_owned())
        );
        assert_eq!(
            plan(&area, 9, (BASE + argv0, b"atomic"), &apple, &entries),
            Err("an argument runs past the end of the argument area".to_owned())
        );
    }

    #[test]
    fn an_area_that_still_holds_a_zeroed_byte_refuses() {
        let env = ["HOME=/Users/me", "OPENAI_API_KEY=sk-canary"];
        let (area, argv0, apple, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        // Zeroed all but the first byte of the key's name: what is left is
        // none of the variables whole, and still the key.
        let mut left = scrubbed(&area, &plan);
        left[4 + entries[1].0 - BASE] = b'O';
        assert_eq!(
            verify(
                &answer(&area),
                &left,
                &plan.span,
                &plan.kept,
                &environment(&env)
            ),
            Err("atomic's argument area still holds what it zeroed".to_owned())
        );
    }

    #[test]
    fn an_area_changed_outside_what_was_zeroed_refuses() {
        let env = ["TZ=UTC", "OPENAI_API_KEY=sk-canary"];
        let (area, argv0, apple, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        let changed = Err("atomic's argument area changed outside what it zeroed".to_owned());
        // An argument, a string the kernel adds, and a kept variable.
        for at in [argv0 + 1, apple[1] - BASE + 1, entries[0].0 - BASE + 3] {
            let mut moved = scrubbed(&area, &plan);
            moved[4 + at] ^= 0x20;
            assert_eq!(
                verify(
                    &answer(&area),
                    &moved,
                    &plan.span,
                    &plan.kept,
                    &environment(&env)
                ),
                changed,
                "{at}"
            );
        }
    }

    #[test]
    fn a_variable_left_whole_after_the_arguments_refuses() {
        let env = ["HOME=/Users/me", "OPENAI_API_KEY=sk-canary"];
        let (area, argv0, apple, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        // The key again among the kernel's own strings, in both answers.
        let mut with_key = area.clone();
        let at = plan.span.end + b"executable_path=/usr/local/bin/atomic\0".len();
        with_key.splice(at..at, b"OPENAI_API_KEY=sk-canary\0".iter().copied());
        assert_eq!(
            verify(
                &answer(&with_key),
                &scrubbed(&with_key, &plan),
                &plan.span,
                &plan.kept,
                &environment(&env)
            ),
            Err("atomic's argument area still holds the variables OPENAI_API_KEY".to_owned())
        );
    }

    #[test]
    fn an_area_whose_arguments_moved_or_shrank_refuses() {
        let env = ["HOME=/Users/me"];
        let (area, argv0, apple, entries) = laid_out(&env);
        let plan = plan(&area, 3, (BASE + argv0, b"atomic"), &apple, &entries).expect("a plan");
        let before = answer(&area);
        let mut fewer = scrubbed(&area, &plan);
        fewer[..4].copy_from_slice(&2i32.to_ne_bytes());
        assert_eq!(
            verify(&before, &fewer, &plan.span, &plan.kept, &environment(&env)),
            Err("atomic's arguments moved in its argument area".to_owned())
        );
        let short = scrubbed(&area, &plan)[..4 + plan.span.end - 1].to_vec();
        assert_eq!(
            verify(&before, &short, &plan.span, &plan.kept, &environment(&env)),
            Err("atomic's argument area changed its length".to_owned())
        );
        assert_eq!(
            verify(&before, &[1, 0], &plan.span, &plan.kept, &environment(&env)),
            Err("the argument area is shorter than its argument count".to_owned())
        );
        assert_eq!(
            verify(
                &before,
                &(-1i32).to_ne_bytes(),
                &plan.span,
                &plan.kept,
                &environment(&env)
            ),
            Err("the argument area gives a negative argument count".to_owned())
        );
    }

    #[test]
    fn an_answer_that_filled_its_buffer_refuses() {
        let short = Err("atomic's argument area may be longer than it could read".to_owned());
        assert_eq!(whole(4096, 4096), short);
        assert_eq!(whole(4097, 4096), short);
        assert_eq!(whole(4095, 4096), Ok(()));
    }

    #[test]
    fn more_than_one_thread_refuses() {
        assert_eq!(alone(1), Ok(()));
        for threads in [0, 2, 7, -1] {
            assert_eq!(
                alone(threads),
                Err(format!(
                    "atomic has {threads} threads where it must have one to move its environment"
                ))
            );
        }
    }

    #[test]
    fn a_name_never_shows_a_value() {
        assert_eq!(name(b"KEY=sk-canary"), "KEY");
        assert_eq!(name(b"sk-canary-without-a-name"), "(one with no name)");
    }
}
