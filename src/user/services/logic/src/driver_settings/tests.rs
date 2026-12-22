use super::*;
use crate::restart_policy::{Attempts, RECORD_BYTES, Then};
use alloc::format;
use alloc::vec;

fn slow() -> Policy {
	Policy { attempts: Attempts::Unlimited, delay: 2000, backoff: 1, max_delay: 2000, reset_after: 60_000, then: Then::Stop }
}

#[test]
fn a_set_reads_back_as_it_was_written() {
	let sent = DriverSettings { revision: 7, default: slow(), named: vec![(String::from("virtio_blk"), Kind::Driver.shipped()), (String::from("xhci"), slow())] };
	assert_eq!(DriverSettings::decode(&sent.encode()), Some(sent.clone()));
	assert_eq!(sent.policy_of("xhci"), slow());
	assert_eq!(sent.policy_of("virtio_blk"), Kind::Driver.shipped());
	assert_eq!(sent.policy_of("ahci"), slow(), "one without an override follows the default");
}

#[test]
fn a_set_cut_anywhere_is_no_set() {
	let sent = DriverSettings { revision: 1, default: Kind::Driver.shipped(), named: vec![(String::from("xhci"), slow())] }.encode();
	for length in 0..sent.len() {
		assert_eq!(DriverSettings::decode(&sent[..length]), None, "cut at {length}");
	}
}

#[test]
fn a_set_no_driver_may_have_is_refused() {
	let with = |default: &str, more: &str| {
		let mut message = TAG.to_vec();
		message.extend_from_slice(&1u64.to_le_bytes());
		message.extend_from_slice(&(more.lines().count() as u32).to_le_bytes());
		message.extend_from_slice(format!("drivers {default}\n{more}").as_bytes());
		DriverSettings::decode(&message)
	};
	let good = Kind::Driver.shipped().text();
	assert!(with(&good, "").is_some());
	assert!(with(&good.replace("then=stop", "then=reboot"), "").is_none(), "a driver never restarts the machine");
	assert!(with(&good.replace("attempts=3", "attempts=0"), "").is_none(), "its first bind is one of them");
	assert!(with(&good.replace("delay=100ms", "delay=1h"), "").is_none(), "a wait longer than the longest wait");
	assert!(with("attempts=3", "").is_none(), "a policy with a parameter missing");
	assert!(with(&good, &format!("service.x {good}\n")).is_none(), "a service's policy among them");
	assert!(with(&good, &format!("driver.x {good}\ndriver.x {good}\n")).is_none(), "the same driver twice");
	assert!(with(&good, &format!("drivers {good}\n")).is_none(), "the default twice");
}

#[test]
fn the_answer_names_its_revision_and_nothing_else_is_one() {
	assert_eq!(applied_revision(&applied(41)), Some(41));
	assert_eq!(applied_revision(b"APPLIED"), None);
	assert_eq!(applied_revision(b"DeviceManager: stopped"), None);
	let mut longer = applied(41);
	longer.push(0);
	assert_eq!(applied_revision(&longer), None);
}

#[test]
fn a_line_is_no_longer_than_a_record_and_its_name() {
	let longest = Policy { attempts: Attempts::Finite(u32::MAX), delay: 2_591_999_999, backoff: 100, max_delay: 2_591_999_999, reset_after: 2_591_999_999, then: Then::Stop };
	assert!(longest.text().len() <= RECORD_BYTES);
	assert!(DriverSettings::decode(&DriverSettings { revision: u64::MAX, default: longest, named: Vec::new() }.encode()).is_some());
}

#[test]
fn no_set_is_longer_than_the_longest_message_over_the_drivers_it_names() {
	let longest = Policy { attempts: Attempts::Finite(u32::MAX), delay: 2_591_999_999, backoff: 100, max_delay: 2_591_999_999, reset_after: 2_591_999_999, then: Then::Stop };
	let names: [&[u8]; 3] = [b"virtio_blk", b"xhci", b"a_driver_with_a_name_of_forty_characters"];
	for count in 0..=names.len() {
		let named = names[..count].iter().map(|name| (String::from(core::str::from_utf8(name).unwrap()), longest)).collect();
		let message = DriverSettings { revision: u64::MAX, default: longest, named }.encode();
		assert!(message.len() <= longest_message(&names[..count]), "{} bytes over {count} drivers", message.len());
		assert!(DriverSettings::decode(&message).is_some());
	}
}
