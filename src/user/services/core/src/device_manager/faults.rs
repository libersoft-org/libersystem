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
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};

// How many binds of each driver there have been.
static BINDS: [AtomicU32; DRIVER_REGISTRY.len()] = [const { AtomicU32::new(0) }; DRIVER_REGISTRY.len()];

// THE WORDS, ASKED FOR ONCE. The kernel reads them from the machine a byte at a time and looks for them in a list first,
// which is some hundredths of a second - and seconds of the boot, asked at every step of every device.
fn words() -> &'static str {
	static WORDS: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
	static LENGTH: AtomicUsize = AtomicUsize::new(0);
	if WORDS.load(Ordering::Acquire).is_null() {
		let kept: &'static mut [u8] = alloc::vec![0u8; 1024].leak();
		let length = boot_drill(kept);
		LENGTH.store(length.min(kept.len()), Ordering::Relaxed);
		WORDS.store(kept.as_mut_ptr(), Ordering::Release);
	}
	// SAFETY: a buffer that is never freed and, once it is published here, never written.
	let kept: &'static [u8] = unsafe { core::slice::from_raw_parts(WORDS.load(Ordering::Acquire), LENGTH.load(Ordering::Relaxed)) };
	core::str::from_utf8(kept).unwrap_or("")
}

// WHAT HAPPENED TO THE DEVICE AT `index`, where that is asked for.
pub(super) fn told(driver: &[u8], index: u64, what: core::fmt::Arguments) {
	if words().split_whitespace().any(|word| word == "trace") {
		machine_log(alloc::format!("drill: {} driver.{} {what} at {index}\n", clock(), core::str::from_utf8(driver).unwrap_or("")).as_bytes());
	}
}

// `driver`'s program was started as `process`, for the device at `index`.
pub(super) fn bound(driver: &[u8], index: u64, process: u64) {
	let Some(at) = DRIVER_REGISTRY.iter().position(|entry| entry.name == driver) else { return };
	let before = BINDS[at].fetch_add(1, Ordering::Relaxed);
	let name = core::str::from_utf8(driver).unwrap_or("");
	let fails = words().split_whitespace().filter_map(|word| word.strip_prefix("bind=")).any(|fault| {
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
