// THE GATES' FAULTS OF A DRIVER'S BIND, in a development build alone, from the words the harness named for the boot - the
// supervisor reads its own among the same ones, see `service_manager/faults.rs`.
//
//   bind=DRIVER:SKIP:COUNT  the first SKIP binds of DRIVER are let be, and the program of each of the COUNT after them is
//                           killed as it is started: a driver that ends before it has said a word
//   trace                   every bind, every end that counts as a failure and every wait for the next bind is written down
//                           with its tick, and with the device's place in the table - a failure with the tick it is
//                           counted from, and a wait with the one it ends at
//
// What comes of it is found out by the code that finds out about any driver that ended.

use super::*;
use core::sync::atomic::{AtomicU32, Ordering};

// How many binds of each driver there have been.
static BINDS: [AtomicU32; DRIVER_REGISTRY.len()] = [const { AtomicU32::new(0) }; DRIVER_REGISTRY.len()];

// WHAT HAPPENED TO THE DEVICE AT `index`, where that is asked for.
pub(super) fn told(driver: &[u8], index: u64, what: core::fmt::Arguments) {
	let mut words = [0u8; 1024];
	let length = boot_drill(&mut words);
	if core::str::from_utf8(&words[..length]).is_ok_and(|words| words.split_whitespace().any(|word| word == "trace")) {
		machine_log(alloc::format!("drill: {} driver.{} {what} at {index}\n", clock(), core::str::from_utf8(driver).unwrap_or("")).as_bytes());
	}
}

// `driver`'s program was started as `process`, for the device at `index`.
pub(super) fn bound(driver: &[u8], index: u64, process: u64) {
	let mut words = [0u8; 1024];
	let length = boot_drill(&mut words);
	let Ok(words) = core::str::from_utf8(&words[..length]) else { return };
	let Some(at) = DRIVER_REGISTRY.iter().position(|entry| entry.name == driver) else { return };
	let before = BINDS[at].fetch_add(1, Ordering::Relaxed);
	let name = core::str::from_utf8(driver).unwrap_or("");
	let fails = words.split_whitespace().filter_map(|word| word.strip_prefix("bind=")).any(|fault| {
		let mut parts = fault.split(':');
		let (named, skip, count) = (parts.next(), parts.next().and_then(|skip| skip.parse::<u32>().ok()), parts.next().and_then(|count| count.parse::<u32>().ok()));
		let (Some(skip), Some(count)) = (skip, count) else { return false };
		named == Some(name) && before >= skip && before - skip < count
	});
	told(driver, index, format_args!("bound{}", if fails { " to fail" } else { "" }));
	if fails {
		signal(process, SIG_KILL);
	}
}
