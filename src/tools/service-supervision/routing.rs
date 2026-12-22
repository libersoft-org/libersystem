//! Where each disk goes: to the storage service that looks at them all, from it to the volume of its format, and nowhere
//! else.

use super::*;
use driver_binding::SystemRoot;

/// Which disk `volume` was given in its `role`, by its place among DeviceManager's.
fn disk_of(volume: &str, role: &str) -> Option<usize> {
	world(|w| {
		let (pid, held) = (w.pid(volume).unwrap(), w.of(volume).role(role));
		let manager = w.pid("device_manager").unwrap();
		let near = w.k.other_end(held).filter(|_| held != 0).inspect(|(owner, _)| assert_eq!(*owner, manager));
		assert!(held == 0 || w.k.holds(pid, held));
		near.map(|(_, near)| w.of("device_manager").blocks.iter().position(|block| *block == near).unwrap())
	})
}

/// The disks of the FAT, ISO and UDF volumes; every other one must be nobody's any more, and each probe the storage
/// service's.
fn routed() -> [Option<usize>; 3] {
	let given = [disk_of("media_storage", "FATBLOCK"), disk_of("iso_storage", "ISOBLOCK"), disk_of("udf_storage", "UDFBLOCK")];
	world(|w| {
		let storage = w.pid("storage_service").unwrap();
		let (blocks, probed) = (w.of("device_manager").blocks.clone(), w.of("device_manager").probed.clone());
		for (at, block) in blocks.iter().enumerate() {
			assert!(given.contains(&Some(at)) || w.k.other_end(*block).is_none(), "disk {at} fills no role and is still held");
		}
		assert!(probed.iter().all(|probe| w.k.other_end(*probe).is_some_and(|(owner, _)| owner == storage)));
	});
	given
}

/// What DeviceManager was told of the disk the system volume is on.
fn told(message: &[u8]) -> usize {
	times(&format!("device_manager took {}", String::from_utf8_lossy(message)))
}

fn told_anything() -> bool {
	let start = format!("device_manager took {}", String::from_utf8_lossy(SystemRoot::TAG));
	world(|w| w.trace.iter().any(|(_, said)| said.starts_with(&start)))
}

#[test]
fn each_disk_goes_to_the_volume_of_its_format() {
	world(|w| w.disks = vec![4, 1, 4, 5, 2, 0, 3, 2]);
	let _bed = up();
	assert_eq!(routed(), [Some(0), Some(4), Some(6)]);
	assert_eq!(told(&SystemRoot::disk_message(3)), 1);
}

#[test]
fn a_disk_that_is_turned_off_goes_nowhere() {
	world(|w| {
		w.disks = vec![4, 1, 4, 5, 2, 0, 3, 2];
		w.excluded = vec![0, 4, 6];
	});
	let _bed = up();
	assert_eq!(routed(), [Some(2), Some(7), None]);
}

// WHICH ARE TURNED OFF IS NOT KNOWN: none is given to anybody, and the volumes come up without one.
#[test]
fn without_the_answer_no_disk_goes_anywhere() {
	world(|w| w.once("device_manager", Script::asked("drivers", How::Never)));
	let mut bed = boot();
	bed.wait_until(6_500, "udf_storage", State::Ready);
	assert_eq!(routed(), [None; 3]);
	assert_eq!(said("the drivers on the system volume gave no complete answer"), 1);
}

// MORE OF THEM THAN A CHANNEL HOLDS MESSAGES, each way.
#[test]
fn many_disks_arrive_whole() {
	world(|w| {
		w.disks = vec![1; 220];
		(w.disks[130], w.disks[217], w.disks[218], w.disks[219]) = (5, 3, 2, 4);
	});
	let _bed = up();
	assert_eq!(routed(), [Some(219), Some(218), Some(217)]);
	assert_eq!(told(&SystemRoot::disk_message(130)), 1);
}

#[test]
fn a_machine_without_a_disk_comes_up() {
	world(|w| w.disks = Vec::new());
	let _bed = up();
	assert_eq!((routed(), told_anything()), ([None; 3], false));
}

// NONE OF THEM IS SAID TO HOLD THE SYSTEM VOLUME: DeviceManager is told nothing, and keeps every one protected.
#[test]
fn nothing_is_said_of_a_root_nobody_named() {
	world(|w| w.disks = vec![1, 4]);
	let _bed = up();
	assert_eq!((routed(), told_anything()), ([Some(1), None, None], false));
}

#[test]
fn a_volume_in_memory_is_on_no_disk() {
	world(|w| w.disks = vec![1, 4]);
	let mut bed = booted(WINDOW, true, false);
	bed.wait_for(WINDOW, |bed| bed.announced);
	assert_eq!((routed(), told(&SystemRoot::memory_message())), ([Some(1), None, None], 1));
}

// ---- a table that cannot be ------------------------------------------------------------

/// The system storage reports `disks` and is not believed: not up, not asked again, and no handle of it kept.
fn is_refused(disks: &[u8], live: bool, why: &str) {
	world(|w| w.disks = disks.to_vec());
	let mut bed = booted(WINDOW, live, false);
	bed.wait_until(500, "storage_service", State::Failed);
	bed.pass_time(100);
	assert!(bed.set.rows[at("storage_service")].reason.contains(why), "{}", bed.set.rows[at("storage_service")].reason);
	assert_eq!((bed.kept.end_of(b"storage_service", CAP_SERVE), told_anything(), bed.formats.len()), (0, false, 0));
	world(|w| {
		assert_eq!(w.processes("storage_service"), 0);
		let probed = w.of("device_manager").probed.clone();
		assert!(probed.iter().all(|probe| w.k.other_end(*probe).is_none()));
	});
}

#[test]
fn a_table_of_the_wrong_length_is_refused() {
	world(|w| w.once("storage_service", Script::asked("table", How::Never)));
	is_refused(&[5, 4], false, "incomplete format table");
}

#[test]
fn a_table_with_an_unknown_format_is_refused() {
	is_refused(&[5, 4, 6], false, "unknown format");
}

#[test]
fn a_table_with_two_system_volumes_is_refused() {
	is_refused(&[5, 1, 5], false, "serving the system volume");
}

#[test]
fn a_table_with_a_disk_under_a_volume_in_memory_is_refused() {
	is_refused(&[5, 4], true, "serving the system volume");
}
