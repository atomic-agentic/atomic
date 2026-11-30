// SPDX-License-Identifier: Apache-2.0

//! The macOS memory watch, against a process table of the tests' own.

use super::{Pid, Processes, Started, Watch};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

/// One process of the table.
#[derive(Clone)]
struct Process {
    started: Started,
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
    killed: Rc<RefCell<Vec<Pid>>>,
}

const LIMIT: u64 = 100;

impl Table {
    fn add(&self, pid: Pid, parent: Pid, group: Pid, footprint: u64) {
        self.processes.borrow_mut().insert(
            pid,
            Process {
                started: (1000, u64::try_from(pid).expect("a pid")),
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
}

impl Processes for Table {
    fn started(&self, pid: Pid) -> std::io::Result<Option<Started>> {
        if let Some(errno) = self.unidentifiable.borrow().get(&pid) {
            return Err(std::io::Error::from_raw_os_error(*errno));
        }
        Ok(self.processes.borrow().get(&pid).map(|p| p.started))
    }
    fn children(&self, pid: Pid) -> std::io::Result<Vec<Pid>> {
        Ok(self
            .processes
            .borrow()
            .iter()
            .filter(|(_, p)| p.parent == pid)
            .map(|(child, _)| *child)
            .collect())
    }
    fn members(&self, group: Pid) -> std::io::Result<Vec<Pid>> {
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
    let mut watch = Watch::new(LIMIT, table.clone());
    assert_eq!(watch.over(10, Some(10)), None);
    assert_eq!(watch.over(10, Some(10)), None);
}

#[test]
fn a_process_of_the_group_over_the_limit_stops_the_command() {
    let table = command();
    // In the group, though not the command's child.
    table.add(20, 1, 10, LIMIT + 1);
    let mut watch = Watch::new(LIMIT, table.clone());
    assert_eq!(watch.over(10, Some(10)), over_by(20, LIMIT + 1));
}

#[test]
fn a_descendant_outside_the_group_is_held_to_the_limit() {
    // A runner's command shares the runner's group; its child is read.
    let table = command();
    table.add(11, 10, 2, LIMIT + 1);
    let mut watch = Watch::new(LIMIT, table.clone());
    assert_eq!(watch.over(10, None), over_by(11, LIMIT + 1));
    // One that left the command's group, and its own child, are read too.
    let table = command();
    table.add(11, 10, 11, 0);
    table.add(12, 11, 11, LIMIT + 7);
    let mut watch = Watch::new(LIMIT, table.clone());
    assert_eq!(watch.over(10, Some(10)), over_by(12, LIMIT + 7));
}

#[test]
fn a_process_found_before_is_still_held_once_its_parent_ends() {
    let table = command();
    table.add(11, 10, 11, 0);
    table.add(12, 11, 11, 0);
    let mut watch = Watch::new(LIMIT, table.clone());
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
    let mut watch = Watch::new(LIMIT, table.clone());
    assert_eq!(watch.over(10, Some(10)), None);
    // 11 ends, and a process of someone else's takes its id.
    table.end(11);
    table.add(11, 1, 11, LIMIT * 5);
    table.change(11, |p| p.started = (2000, 0));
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
    let mut watch = Watch::new(LIMIT, table.clone());
    assert_eq!(watch.over(10, Some(10)), None);
    // Started after the last reading, by one found then.
    table.add(13, 12, 11, 0);
    // The command ends, and its id is free for another process.
    table.end(10);
    table.add(10, 1, 10, 0);
    table.change(10, |p| p.started = (3000, 0));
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
    let mut watch = Watch::new(LIMIT, table.clone());
    assert_eq!(watch.over(10, Some(10)), None);
    // 11 cannot be identified now, so the last look fails and what was
    // found before is killed; 12's id is another process's by now, and that
    // one is left.
    table.unidentifiable.borrow_mut().insert(11, libc::EPERM);
    table.end(12);
    table.add(12, 1, 12, 0);
    table.change(12, |p| p.started = (4000, 0));
    drop(watch);
    assert_eq!(table.killed(), vec![10, 11]);
}

#[test]
fn what_cannot_be_read_or_identified_stops_the_command() {
    let table = command();
    table.add(11, 10, 10, 0);
    table.change(11, |p| p.footprint = Err(libc::EPERM));
    let mut watch = Watch::new(LIMIT, table.clone());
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
    let mut watch = Watch::new(LIMIT, table.clone());
    let stopped = watch.over(10, Some(10)).expect("stopped");
    assert!(
        stopped.starts_with(
            "atomic stopped it: process 11 could not be identified to hold its memory limit ("
        ),
        "{stopped}"
    );
}
