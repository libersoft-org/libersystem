use super::*;
use alloc::vec;

const WANTED: MediaFormats = MediaFormats { fat: 4, iso: 2, udf: 3 };

// The nine answers a machine with everything sends, and the exclusions.
fn answers(excluded: &[u8]) -> Vec<(Vec<u8>, u64)> {
	let mut exclude = EXCLUDE_TAG.to_vec();
	exclude.extend_from_slice(excluded);
	vec![
		(b"NET\x01".to_vec(), 0),
		(b"GPU\x01".to_vec(), 0),
		(b"SND\x00".to_vec(), 0),
		(b"INPUT\x01".to_vec(), 0),
		(b"USB\x01".to_vec(), 0),
		(b"USBBUS".to_vec(), 0),
		(b"INPUT2\x00".to_vec(), 0),
		(b"KEYS".to_vec(), 70),
		(b"TRUSTEDKEYS".to_vec(), 71),
		(exclude, 0),
	]
}

fn take_all(staged: &mut Staged, messages: &[(Vec<u8>, u64)]) -> Result<(), Failed> {
	messages.iter().try_for_each(|(message, handle)| staged.take(message, *handle))
}

#[test]
fn the_whole_set_is_read_in_any_order() {
	let mut messages = answers(&[0, 1, 0]);
	for turn in 0..messages.len() {
		messages.rotate_left(1);
		let mut staged = Staged::new(3).unwrap();
		take_all(&mut staged, &messages).unwrap();
		let answers = staged.finish().unwrap();
		assert_eq!((answers.net, answers.gpu, answers.snd, answers.input, answers.usb, answers.usb_pointer), (true, true, false, true, true, false), "turn {turn}");
		assert_eq!((answers.keys, answers.trusted_keys, answers.excluded), (70, 71, vec![false, true, false]));
	}
}

#[test]
fn a_set_missing_any_one_answer_gives_back_its_channels_and_nothing_else() {
	for missing in 0..ANSWERS {
		let mut messages = answers(&[0]);
		let (tag, _) = messages.remove(missing);
		let mut staged = Staged::new(1).unwrap();
		take_all(&mut staged, &messages).unwrap();
		assert!(!staged.complete());
		let held = staged.finish().unwrap_err();
		assert_eq!(held, [if tag == b"KEYS" { 0 } else { 70 }, if tag == b"TRUSTEDKEYS" { 0 } else { 71 }], "without {tag:?}");
	}
}

#[test]
fn the_two_tags_that_open_with_another_are_told_apart() {
	let mut staged = Staged::new(0).unwrap();
	staged.take(b"INPUT2\x01", 0).unwrap();
	staged.take(b"USBBUS", 0).unwrap();
	assert!(staged.seen[INPUT2] && staged.seen[8] && !staged.seen[INPUT] && !staged.seen[USB]);
	staged.take(b"INPUT\x00", 0).unwrap();
	staged.take(b"USB\x00", 0).unwrap();
	assert!(staged.facts[INPUT2] && !staged.facts[INPUT] && !staged.facts[USB]);
}

#[test]
fn a_malformed_answer_and_a_repeated_one_are_refused() {
	// An answer cut short, one too long, a flag that is not one, `INPUT` with the digit of the other tag for a flag, a
	// tag nobody knows, exclusions for a different number of probes, and a handle where none belongs.
	for (message, handle) in [
		(&b"NET"[..], 0),
		(b"NET\x01\x00", 0),
		(b"GPU\x02", 0),
		(b"INPUT2", 0),
		(b"", 0),
		(b"WHAT\x01", 0),
		(b"EXCLUDE\x00", 0),
		(b"EXCLUDE\x00\x00\x00", 0),
		(b"EXCLUDE\x00\x02", 0),
		(b"USBBUS\x01", 0),
		(b"KEYS\x01", 9),
		(b"NET\x01", 9),
		(b"EXCLUDE\x00\x00", 9),
	] {
		let mut staged = Staged::new(2).unwrap();
		assert_eq!(staged.take(message, handle), Err(Failed::Malformed), "{message:?} with {handle}");
	}
	for (message, handle) in answers(&[0, 0]) {
		let mut staged = Staged::new(2).unwrap();
		staged.take(&message, handle).unwrap();
		assert_eq!(staged.take(&message, handle), Err(Failed::Repeated), "{message:?}");
	}
}

#[test]
fn the_receive_buffer_holds_one_byte_more_than_the_longest_answer() {
	assert_eq!(Staged::message_bytes(0, 4096), Some(13), "`TRUSTEDKEYS` and a flag's room, and one to see a longer one by");
	assert_eq!(Staged::message_bytes(100, 4096), Some(108));
	assert_eq!(Staged::message_bytes(4089, 4096), Some(4097));
	assert_eq!(Staged::message_bytes(4090, 4096), None);
	assert_eq!(Staged::message_bytes(usize::MAX, 4096), None);
}

// Every handle the machine had is either in a role or closed, and none of them twice.
fn chosen(handles: &[u64], formats: &[u8], excluded: &[bool]) -> MediaRoles {
	let mut held = handles.to_vec();
	let mut closed: Vec<u64> = Vec::new();
	let roles = choose(&mut held, formats, excluded, WANTED, |handle| closed.push(handle));
	assert!(held.is_empty(), "nothing is left for a later start to take");
	let mut accounted = closed.clone();
	accounted.extend([roles.fat, roles.iso, roles.udf].into_iter().filter(|handle| *handle != 0));
	accounted.sort_unstable();
	let mut all: Vec<u64> = handles.iter().copied().filter(|handle| *handle != 0).collect();
	all.sort_unstable();
	assert_eq!(accounted, all, "closed {closed:?}, chose {roles:?}");
	for (at, handle) in handles.iter().enumerate() {
		if excluded.get(at) == Some(&true) && *handle != 0 {
			assert!(closed.contains(handle), "an excluded disk reaches no role");
		}
	}
	roles
}

#[test]
fn each_role_takes_the_first_eligible_disk_of_its_format() {
	// The system disk, two FAT disks, an ISO and two UDF disks.
	let handles = [10, 11, 12, 13, 14, 15];
	let formats = [5, 4, 4, 2, 3, 3];
	assert_eq!(chosen(&handles, &formats, &[false; 6]), MediaRoles { fat: 11, iso: 13, udf: 14 });
	assert_eq!(chosen(&handles, &formats, &[false, true, false, false, false, false]), MediaRoles { fat: 12, iso: 13, udf: 14 }, "the first FAT disk excluded, the second takes its place");
	assert_eq!(chosen(&handles, &formats, &[false, true, true, false, false, false]), MediaRoles { fat: 0, iso: 13, udf: 14 }, "both excluded, the role is empty");
	assert_eq!(chosen(&handles, &formats, &[true; 6]), MediaRoles::default());
}

#[test]
fn a_controller_with_several_disks_loses_every_position() {
	// Positions 1 and 2 are two namespaces of one controller; position 3 is on another.
	assert_eq!(chosen(&[10, 11, 12, 13], &[5, 4, 2, 4], &[false, true, true, false]), MediaRoles { fat: 13, iso: 0, udf: 0 });
}

#[test]
fn an_empty_position_and_one_nothing_was_said_about_are_passed_over() {
	assert_eq!(chosen(&[10, 0, 12], &[5, 4, 4], &[false; 3]), MediaRoles { fat: 12, iso: 0, udf: 0 });
	assert_eq!(chosen(&[10, 11], &[5, 4], &[false]), MediaRoles::default(), "no exclusion answer for it");
	assert_eq!(chosen(&[10, 11], &[5], &[false; 2]), MediaRoles::default(), "no format for it");
	assert_eq!(chosen(&[], &[], &[]), MediaRoles::default());
}
