// SPDX-License-Identifier: Apache-2.0

//! Native Astro and TypeScript services for in-memory compiler inputs.
//! The host owns the worker process, frozen source graph and standard library.

pub mod astro_parser;
pub mod typescript;
