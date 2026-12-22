#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use base_proto::generated::liber::base::v1::Error;
use observability_proto::generated::liber::observability::v1::{Graph, RestartChange, RestartParameter, SupervisorStat};

unsafe extern "Rust" {
	#[link_name = "liber_channel_liber_observability_system_graph_snapshot"]
	fn system_graph_snapshot(chan: u64) -> Option<Result<Graph, Error>>;
	#[link_name = "liber_channel_liber_observability_supervisor_status"]
	fn supervisor_status(chan: u64) -> Option<Result<Vec<SupervisorStat>, Error>>;
	#[link_name = "liber_channel_liber_observability_restart_policy_set"]
	fn restart_policy_set(chan: u64, target: &str, parameters: &[RestartParameter]) -> Option<Result<Vec<RestartChange>, Error>>;
	#[link_name = "liber_channel_liber_observability_restart_policy_reset"]
	fn restart_policy_reset(chan: u64, target: &str) -> Option<Result<Vec<RestartChange>, Error>>;
}

#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct SystemGraphClient {
	chan: u64,
}

impl SystemGraphClient {
	#[inline(always)]
	pub const fn new(chan: u64) -> Self {
		Self { chan }
	}

	#[inline(always)]
	pub fn snapshot(&mut self) -> Option<Result<Graph, Error>> {
		unsafe { system_graph_snapshot(self.chan) }
	}
}

#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct SupervisorClient {
	chan: u64,
}

impl SupervisorClient {
	#[inline(always)]
	pub const fn new(chan: u64) -> Self {
		Self { chan }
	}

	#[inline(always)]
	pub fn status(&mut self) -> Option<Result<Vec<SupervisorStat>, Error>> {
		unsafe { supervisor_status(self.chan) }
	}
}

#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct RestartPolicyClient {
	chan: u64,
}

impl RestartPolicyClient {
	#[inline(always)]
	pub const fn new(chan: u64) -> Self {
		Self { chan }
	}

	#[inline(always)]
	pub fn set(&mut self, target: &str, parameters: &[RestartParameter]) -> Option<Result<Vec<RestartChange>, Error>> {
		unsafe { restart_policy_set(self.chan, target, parameters) }
	}

	#[inline(always)]
	pub fn reset(&mut self, target: &str) -> Option<Result<Vec<RestartChange>, Error>> {
		unsafe { restart_policy_reset(self.chan, target) }
	}
}
