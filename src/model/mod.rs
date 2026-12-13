//! Shared contracts between controller, hub and CLI. Changing a type here is a protocol change:
#![allow(dead_code)]
//! bump `proto::PROTOCOL_VERSION` when a change is not backward compatible.

pub mod event;
pub mod proto;
pub mod spec;
