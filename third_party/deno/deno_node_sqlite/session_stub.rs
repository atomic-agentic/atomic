// atomic: stand-ins for SQLite's session extension.
//
// libsqlite3-sys only declares these when its `session` feature is on, and
// that feature runs bindgen (libclang) at build time. Without it the session
// extension is not compiled into SQLite, so every entry point here reports
// SQLITE_ERROR and node:sqlite's createSession() and applyChangeset() fail
// with an error instead of working.
#![allow(non_camel_case_types, clippy::missing_safety_doc)]

use std::ffi::c_char;
use std::ffi::c_int;
use std::ffi::c_void;

use rusqlite::ffi::sqlite3;
use rusqlite::ffi::SQLITE_ERROR;

#[repr(C)]
pub struct sqlite3_session {
  _private: [u8; 0],
}

#[repr(C)]
pub struct sqlite3_changeset_iter {
  _private: [u8; 0],
}

pub const SQLITE_CHANGESET_ABORT: c_int = 2;

pub unsafe extern "C" fn sqlite3session_create(
  _db: *mut sqlite3,
  _z_db: *const c_char,
  pp_session: *mut *mut sqlite3_session,
) -> c_int {
  // SAFETY: the caller passes a valid out pointer.
  unsafe { *pp_session = std::ptr::null_mut() };
  SQLITE_ERROR
}

pub unsafe extern "C" fn sqlite3session_attach(
  _s: *mut sqlite3_session,
  _z_tab: *const c_char,
) -> c_int {
  SQLITE_ERROR
}

pub unsafe extern "C" fn sqlite3session_delete(_s: *mut sqlite3_session) {}

pub unsafe extern "C" fn sqlite3session_changeset(
  _s: *mut sqlite3_session,
  _pn: *mut c_int,
  _pp: *mut *mut c_void,
) -> c_int {
  SQLITE_ERROR
}

pub unsafe extern "C" fn sqlite3session_patchset(
  _s: *mut sqlite3_session,
  _pn: *mut c_int,
  _pp: *mut *mut c_void,
) -> c_int {
  SQLITE_ERROR
}

pub unsafe extern "C" fn sqlite3changeset_apply(
  _db: *mut sqlite3,
  _n: c_int,
  _p: *mut c_void,
  _x_filter: Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>,
  _x_conflict: Option<
    unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int,
  >,
  _ctx: *mut c_void,
) -> c_int {
  SQLITE_ERROR
}
