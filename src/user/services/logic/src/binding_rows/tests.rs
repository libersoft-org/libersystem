use super::*;
use crate::restart_policy::{Attempts, Kind, Policy, Then};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use base_proto::codec::Handles;
use device_proto::generated::liber::device::v1::{BindingRecord, BindingState, Error, FailureCause, ProviderInfo, ProviderKind, device, provider_catalogue};

const LONGEST_NAME: usize = 31;

fn longest_row() -> BindingRecord {
	BindingRecord { index: u32::MAX, bus: u32::MAX, dev: u32::MAX, func: u32::MAX, generation: u64::MAX, state: BindingState::Backoff, cause: FailureCause::DriverMissing, attempts: u32::MAX, artifact: "n".repeat(LONGEST_NAME), rule: u32::MAX, providers: u32::MAX, resources: u32::MAX, platform: Some(u32::MAX), memory_used: u64::MAX, memory_peak: u64::MAX, dma_used: u64::MAX, policy: "p".repeat(RECORD_BYTES), exemption: String::from(if MAY_HOLD_THE_VOLUME.len() > HOLDS_THE_VOLUME.len() { MAY_HOLD_THE_VOLUME } else { HOLDS_THE_VOLUME }), spent: u32::MAX, due_ms: Some(u64::MAX) }
}

struct Rows(usize);

impl provider_catalogue::Service for Rows {
	fn subscribe(&mut self, _kind: ProviderKind) -> Vec<ProviderInfo> {
		Vec::new()
	}
	fn bindings(&mut self) -> Vec<BindingRecord> {
		vec![longest_row(); self.0]
	}
	fn open(&mut self, _provider: ProviderInfo) -> Result<u64, Error> {
		Err(Error::Denied)
	}
}

impl device::Service for Rows {
	fn list(&mut self) -> Result<Vec<device_proto::generated::liber::device::v1::DeviceEntry>, Error> {
		Ok(Vec::new())
	}
	fn get(&mut self, _index: u32) -> Result<device_proto::generated::liber::device::v1::DeviceEntry, Error> {
		Err(Error::NotFound)
	}
	fn bindings(&mut self) -> Result<Vec<BindingRecord>, Error> {
		Ok(vec![longest_row(); self.0])
	}
}

// The bound is held to the generated writer, so a field added to the row without a place here fails.
#[test]
fn the_bound_is_what_the_longest_rows_take_and_not_a_byte_more() {
	for rows in [0, 1, 128] {
		let bound = reply_bytes(rows, LONGEST_NAME);
		let mut out = vec![0u8; bound];
		let request = [&provider_catalogue::OP_BINDINGS.to_le_bytes()[..], &7u32.to_le_bytes()].concat();
		let written = provider_catalogue::dispatch(&mut Rows(rows), &request, &mut Handles::new(), &mut out, &mut Handles::new());
		assert_eq!(written, Some(bound));
		if rows != 0 {
			let short = provider_catalogue::dispatch(&mut Rows(rows), &request, &mut Handles::new(), &mut out[..bound - 1], &mut Handles::new());
			assert_eq!(short, None, "a byte less and nothing is answered");
		}
	}
}

// And the program that forwards it adds one byte: that it is an answer and not a refusal.
#[test]
fn what_device_service_forwards_is_a_byte_longer() {
	let bound = reply_bytes(128, LONGEST_NAME) + 1;
	let mut out = vec![0u8; bound];
	let request = [&device::OP_BINDINGS.to_le_bytes()[..], &7u32.to_le_bytes()].concat();
	assert_eq!(device::dispatch(&mut Rows(128), &request, &mut Handles::new(), &mut out, &mut Handles::new()), Some(bound));
}

#[test]
fn no_policy_is_longer_than_a_row_has_room_for() {
	let day = 24 * 60 * 60 * 1000;
	let long = Policy { attempts: Attempts::Finite(u32::MAX), delay: 30 * day - 1, backoff: 100, max_delay: 30 * day - 1, reset_after: 30 * day - 1, then: Then::Reboot };
	assert!(long.text().len() <= RECORD_BYTES);
	assert!(Kind::Driver.shipped().text().len() <= RECORD_BYTES);
}
