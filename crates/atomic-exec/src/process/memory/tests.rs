// SPDX-License-Identifier: Apache-2.0

//! The macOS memory watch, against a process table of the tests' own.

use super::{Identity, Pid, Processes, Unique, Watch};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

/// One process of the table.
#[derive(Clone)]
struct Process {
    /// Who it is.
    id: Unique,
    parent: Pid,
    group: Pid,
    /// Its footprint, or the errno reading it fails with.
    footprint: Result<u64, i32>,
}

/// A process table the tests change between readings, and the processes
/// the watch killed.
#[derive(Clone, Default)]
struct Table {
    processes: Rc<RefCell<BTreeMap<Pid, Process>>>,
    /// Pids whose identity cannot be read, with the errno.
    unidentifiable: Rc<RefCell<BTreeMap<Pid, i32>>>,
    /// Pids whose children cannot be listed, with the errno.
    unlistable: Rc<RefCell<BTreeMap<Pid, i32>>>,
    /// Groups whose members cannot be listed, with the errno.
    unlistable_groups: Rc<RefCell<BTreeMap<Pid, i32>>>,
    /// Pids another process takes, as the given look of all that identify
    /// the pid begins: one that takes the id between a look that found it
    /// and the next.
    taken_over: Rc<RefCell<BTreeMap<Pid, (usize, Process)>>>,
    /// How many times each pid was identified.
    identified: Rc<RefCell<BTreeMap<Pid, usize>>>,
    killed: Rc<RefCell<Vec<Pid>>>,
}

const LIMIT: u64 = 100;

/// The process the watch runs in: atomic, or the runner.
const ATOMIC: Pid = 2;

impl Table {
    fn add(&self, pid: Pid, parent: Pid, group: Pid, footprint: u64) {
        self.processes.borrow_mut().insert(
            pid,
            Process {
                id: 1000 + u64::try_from(pid).expect("a pid"),
                parent,
                group,
                footprint: Ok(footprint),
            },
        );
    }

    fn change(&self, pid: Pid, f: impl FnOnce(&mut Process)) {
        f(self
            .processes
            .borrow_mut()
            .get_mut(&pid)
            .expect("a process"));
    }

    /// `pid` ends; its children pass to launchd, as on macOS.
    fn end(&self, pid: Pid) {
        let mut table = self.processes.borrow_mut();
        table.remove(&pid);
        for process in table.values_mut() {
            if process.parent == pid {
                process.parent = 1;
            }
        }
    }

    fn killed(&self) -> Vec<Pid> {
        self.killed.borrow().clone()
    }

    /// What was killed, in order of pid.
    fn killed_sorted(&self) -> Vec<Pid> {
        let mut killed = self.killed();
        killed.sort_unstable();
        killed
    }

    /// Another user's process takes `pid`'s id just before the next look
    /// that identifies it: after the listing that names it, for one not yet
    /// identified.
    fn taken_before_identified(&self, pid: Pid, group: Pid) {
        self.taken_before_look(pid, group, 1);
    }

    /// Another user's process takes `pid`'s id just before the `look`th
    /// look from now that identifies it.
    fn taken_before_look(&self, pid: Pid, group: Pid, look: usize) {
        let at = self.identified.borrow().get(&pid).copied().unwrap_or(0) + look;
        self.taken_over.borrow_mut().insert(
            pid,
            (
                at,
                Process {
                    id: 9000 + u64::try_from(pid).expect("a pid"),
                    parent: 1,
                    group,
                    footprint: Ok(LIMIT * 9),
                },
            ),
        );
    }
}

impl Processes for Table {
    fn identify(&self, pid: Pid) -> std::io::Result<Option<Identity>> {
        let look = {
            let mut identified = self.identified.borrow_mut();
            let looks = identified.entry(pid).or_default();
            *looks += 1;
            *looks
        };
        let mut taken = self.taken_over.borrow_mut();
        if taken.get(&pid).is_some_and(|(at, _)| *at == look) {
            let (_, other) = taken.remove(&pid).expect("taken");
            self.processes.borrow_mut().insert(pid, other);
        }
        drop(taken);
        if let Some(errno) = self.unidentifiable.borrow().get(&pid) {
            return Err(std::io::Error::from_raw_os_error(*errno));
        }
        Ok(self.processes.borrow().get(&pid).map(|p| Identity {
            id: p.id,
            parent: p.parent,
            group: p.group,
        }))
    }
    fn children(&self, pid: Pid) -> std::io::Result<Vec<Pid>> {
        if let Some(errno) = self.unlistable.borrow().get(&pid) {
            return Err(std::io::Error::from_raw_os_error(*errno));
        }
        Ok(self
            .processes
            .borrow()
            .iter()
            .filter(|(_, p)| p.parent == pid)
            .map(|(child, _)| *child)
            .collect())
    }
    fn members(&self, group: Pid) -> std::io::Result<Vec<Pid>> {
        if let Some(errno) = self.unlistable_groups.borrow().get(&group) {
            return Err(std::io::Error::from_raw_os_error(*errno));
        }
        Ok(self
            .processes
            .borrow()
            .iter()
            .filter(|(_, p)| p.group == group)
            .map(|(member, _)| *member)
            .collect())
    }
    fn footprint(&self, pid: Pid) -> std::io::Result<Option<u64>> {
        match self.processes.borrow().get(&pid).map(|p| p.footprint) {
            None => Ok(None),
            Some(Ok(bytes)) => Ok(Some(bytes)),
            Some(Err(errno)) => Err(std::io::Error::from_raw_os_error(errno)),
        }
    }
    fn kill(&self, pid: Pid) {
        self.killed.borrow_mut().push(pid);
    }
}

/// The command, 10, leads group 10 under atomic, 2.
fn command() -> Table {
    let table = Table::default();
    table.add(2, 1, 2, 0);
    table.add(10, 2, 10, 10);
    table
}

fn over_by(pid: Pid, held: u64) -> Option<String> {
    Some(format!(
        "atomic stopped it: process {pid} held {held} bytes, more than its memory limit of {LIMIT}"
    ))
}

#[test]
fn every_process_of_the_command_within_its_limit_runs_on() {
    let table = command();
    table.add(11, 10, 10, LIMIT);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    assert_eq!(watch.over(10, Some(10)), None);
}

#[test]
fn a_process_of_the_group_over_the_limit_stops_the_command() {
    let table = command();
    // In the group, though not the command's child.
    table.add(20, 1, 10, LIMIT + 1);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), over_by(20, LIMIT + 1));
}

#[test]
fn a_descendant_outside_the_group_is_held_to_the_limit() {
    // A runner's command shares the runner's group; its child is read.
    let table = command();
    table.add(11, 10, 2, LIMIT + 1);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, None), over_by(11, LIMIT + 1));
    // One that left the command's group, and its own child, are read too.
    let table = command();
    table.add(11, 10, 11, 0);
    table.add(12, 11, 11, LIMIT + 7);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), over_by(12, LIMIT + 7));
}

#[test]
fn a_process_found_before_is_still_held_once_its_parent_ends() {
    let table = command();
    table.add(11, 10, 11, 0);
    table.add(12, 11, 11, 0);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    // 11 ends, so 12 is no one's descendant now, in a group of its own.
    table.end(11);
    table.change(12, |p| p.footprint = Ok(LIMIT + 3));
    assert_eq!(watch.over(10, Some(10)), over_by(12, LIMIT + 3));
}

#[test]
fn a_process_whose_id_was_taken_again_is_neither_read_nor_killed() {
    let table = command();
    table.add(11, 10, 11, 0);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    // 11 ends, and a process of someone else's takes its id.
    table.end(11);
    table.add(11, 1, 11, LIMIT * 5);
    table.change(11, |p| p.id = 2000);
    assert_eq!(watch.over(10, Some(10)), None);
    drop(watch);
    // The command itself, still running here, and not the other 11.
    assert_eq!(table.killed(), vec![10]);
}

#[test]
fn every_process_found_is_killed_when_the_watch_ends() {
    let table = command();
    table.add(11, 10, 11, 0);
    table.add(12, 11, 11, 0);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    // Unique after the last reading, by one found then.
    table.add(13, 12, 11, 0);
    // The command ends, and its id is free for another process.
    table.end(10);
    table.add(10, 1, 10, 0);
    table.change(10, |p| p.id = 3000);
    drop(watch);
    let mut killed = table.killed();
    killed.sort_unstable();
    assert_eq!(killed, vec![11, 12, 13]);
}

#[test]
fn a_process_that_cannot_be_identified_is_killed_when_the_watch_ends() {
    let table = command();
    table.add(11, 10, 11, 0);
    table.add(12, 10, 12, 0);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    // 11 cannot be identified now, so the last look fails and what was
    // found before is killed; 12's id is another process's by now, and that
    // one is left.
    table.unidentifiable.borrow_mut().insert(11, libc::EPERM);
    table.end(12);
    table.add(12, 1, 12, 0);
    table.change(12, |p| p.id = 4000);
    drop(watch);
    assert_eq!(table.killed(), vec![10, 11]);
}

#[test]
fn what_cannot_be_read_or_identified_stops_the_command() {
    let table = command();
    table.add(11, 10, 10, 0);
    table.change(11, |p| p.footprint = Err(libc::EPERM));
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    let stopped = watch.over(10, Some(10)).expect("stopped");
    assert!(
        stopped.starts_with(
            "atomic stopped it: the memory of process 11 could not be read to hold its limit ("
        ),
        "{stopped}"
    );
    let table = command();
    table.add(11, 10, 10, 0);
    table.unidentifiable.borrow_mut().insert(11, libc::EACCES);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    let stopped = watch.over(10, Some(10)).expect("stopped");
    assert!(
        stopped.starts_with(
            "atomic stopped it: process 11 could not be identified to hold its memory limit ("
        ),
        "{stopped}"
    );
}

#[test]
fn a_listed_process_whose_id_is_taken_before_it_is_identified_is_neither_read_nor_killed() {
    // 11, the command's child in a session of its own, ends after the
    // listing names it, and another user's process takes its id.
    let table = command();
    table.add(11, 10, 11, 0);
    table.taken_before_identified(11, 77);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    drop(watch);
    assert_eq!(table.killed(), vec![10], "the other 11 was killed");
    // 20, a member of the command's group, likewise.
    let table = command();
    table.add(20, 1, 10, 0);
    table.taken_before_identified(20, 88);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    drop(watch);
    assert_eq!(table.killed(), vec![10], "the other 20 was killed");
}

#[test]
fn an_error_still_finds_the_rest_and_what_cannot_be_identified_is_killed() {
    let table = command();
    table.add(11, 10, 11, 0);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    // 13 cannot be identified, and 11 has started 14 since the last
    // reading: the reading stops the command, and still finds 14.
    table.add(13, 10, 13, 0);
    table.unidentifiable.borrow_mut().insert(13, libc::EPERM);
    table.add(14, 11, 11, 0);
    let stopped = watch.over(10, Some(10)).expect("stopped");
    assert!(
        stopped.starts_with(
            "atomic stopped it: process 13 could not be identified to hold its memory limit ("
        ),
        "{stopped}"
    );
    drop(watch);
    assert_eq!(table.killed_sorted(), vec![10, 11, 13, 14]);
    // The children of 11 cannot be listed: the command stops, and what
    // else it started, 13 and its child 15, is found and killed with it.
    let table = command();
    table.add(11, 10, 11, 0);
    table.add(13, 10, 13, 0);
    table.add(15, 13, 13, 0);
    table.unlistable.borrow_mut().insert(11, libc::EPERM);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    let stopped = watch.over(10, Some(10)).expect("stopped");
    assert!(
        stopped.starts_with(
            "atomic stopped it: the processes process 11 started could not be listed to hold \
             its memory limit ("
        ),
        "{stopped}"
    );
    drop(watch);
    assert_eq!(table.killed_sorted(), vec![10, 11, 13, 15]);
    // The group's members cannot be listed: what the command started is
    // still found, and killed with it.
    let table = command();
    table.add(11, 10, 10, 0);
    table.unlistable_groups.borrow_mut().insert(10, libc::EPERM);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    let stopped = watch.over(10, Some(10)).expect("stopped");
    assert!(
        stopped.starts_with(
            "atomic stopped it: its processes could not be listed to hold its memory limit ("
        ),
        "{stopped}"
    );
    drop(watch);
    assert_eq!(table.killed_sorted(), vec![10, 11]);
}

#[test]
fn each_process_is_identified_once_a_reading_however_it_is_reached() {
    // 11 is the command's child, a member of its group and found before;
    // 12 is 11's child and a member too.
    let table = command();
    table.add(11, 10, 10, 0);
    table.add(12, 11, 10, 0);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    assert_eq!(watch.over(10, Some(10)), None);
    let identified = table.identified.borrow().clone();
    assert_eq!(
        identified,
        BTreeMap::from([(10, 2), (11, 2), (12, 2)]),
        "two readings"
    );
}

#[test]
fn under_a_runner_its_group_is_the_commands_but_the_runner_is_never_read_or_killed() {
    // The runner, 2, leads group 2 and holds more than the limit itself; its
    // command, 10, runs in that group, and 20, which 10 started through a
    // parent that has ended, is in it too.
    let table = Table::default();
    table.add(ATOMIC, 1, ATOMIC, LIMIT * 4);
    table.add(10, ATOMIC, ATOMIC, 0);
    table.add(20, 1, ATOMIC, LIMIT + 2);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(2)), over_by(20, LIMIT + 2));
    drop(watch);
    assert_eq!(table.killed_sorted(), vec![10, 20]);
}

/// On macOS a process is identified whoever it belongs to: launchd, root's,
/// as well as this one, with its parent and group.
#[cfg(target_os = "macos")]
#[test]
fn the_system_identifies_any_users_process_with_its_parent_and_group() {
    use super::System;
    let own = Pid::try_from(std::process::id()).expect("a pid");
    let me = System.identify(own).expect("identified").expect("running");
    // SAFETY: getppid and getpgrp take nothing and cannot fail.
    #[allow(unsafe_code)]
    let (parent, group) = unsafe { (libc::getppid(), libc::getpgrp()) };
    assert_eq!((me.parent, me.group), (parent, group));
    assert_eq!(System.identify(own).expect("again"), Some(me));
    let launchd = System
        .identify(1)
        .expect("launchd, root's, is identified")
        .expect("launchd runs");
    assert_ne!(launchd.id, me.id);
    assert_eq!(launchd.parent, 0);
}

#[test]
fn a_process_whose_id_is_taken_as_the_watch_ends_is_not_killed() {
    let table = command();
    table.add(11, 10, 11, 0);
    let mut watch = Watch::new(LIMIT, table.clone(), ATOMIC);
    assert_eq!(watch.over(10, Some(10)), None);
    // The last look still finds 11, which ends and whose id another
    // process takes before the kill looks at it once more.
    table.taken_before_look(11, 77, 2);
    drop(watch);
    assert_eq!(table.killed(), vec![10], "the other 11 was killed");
}
