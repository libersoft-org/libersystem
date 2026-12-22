use super::*;
use alloc::vec;

fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
	entries.iter().map(|(key, value)| (String::from(*key), String::from(*value))).collect()
}

fn stored(entries: &[(&str, &str)]) -> Vec<u8> {
	encode(entries.iter().copied())
}

#[test]
fn a_tree_reads_back_as_it_was_written() {
	let entries = [("system.name", "LiberSystem"), ("device.policy.0.5.0", "disabled"), ("empty", ""), ("česky", "ž")];
	let read = decode(&stored(&entries));
	assert_eq!(read.status, Status::Complete);
	assert_eq!(read.entries, pairs(&entries));
}

#[test]
fn a_file_written_before_the_codec_was_shared_is_still_read() {
	let mut bytes = b"LSCFGTR1".to_vec();
	bytes.extend_from_slice(&[1, 0, 0, 0, 3, 0]);
	bytes.extend_from_slice(b"key");
	bytes.extend_from_slice(&[5, 0]);
	bytes.extend_from_slice(b"value");
	assert_eq!(stored(&[("key", "value")]), bytes, "and written the same way");
	let read = decode(&bytes);
	assert_eq!((read.status, read.entries), (Status::Complete, pairs(&[("key", "value")])));
}

#[test]
fn an_empty_tree_is_a_whole_one() {
	let read = decode(&stored(&[]));
	assert_eq!((read.status, read.entries.len()), (Status::Complete, 0));
}

#[test]
fn a_later_record_overrides_an_earlier_one_in_its_place() {
	let read = decode(&stored(&[("a", "1"), ("b", "2"), ("a", "3")]));
	assert_eq!((read.status, read.entries), (Status::Complete, pairs(&[("a", "3"), ("b", "2")])));
}

#[test]
fn bytes_that_are_not_a_tree_hold_nothing() {
	for bytes in [&b""[..], b"LSCFGTR", b"LSCFGTR1\x01\x00\x00", b"LSCFGTR2\x00\x00\x00\x00"] {
		let read = decode(bytes);
		assert_eq!((read.status, read.entries.len()), (Status::NotATree, 0), "{bytes:?}");
	}
}

#[test]
fn a_torn_tree_keeps_its_whole_records_and_says_it_is_torn() {
	let whole = stored(&[("a", "1"), ("b", "2")]);
	let first = stored(&[("a", "1")]).len();
	for cut in HEADER..whole.len() {
		let read = decode(&whole[..cut]);
		assert_eq!(read.status, Status::Incomplete, "cut at {cut}");
		assert_eq!(read.entries, if cut < first { vec![] } else { pairs(&[("a", "1")]) }, "cut at {cut}");
	}
	let mut longer = whole.clone();
	longer.push(0);
	assert_eq!(decode(&longer).status, Status::Incomplete, "bytes the count does not account for");
	let mut broken = whole;
	*broken.last_mut().unwrap() = 0xff;
	let read = decode(&broken);
	assert_eq!((read.status, read.entries), (Status::Incomplete, pairs(&[("a", "1")])), "a value that is not UTF-8");
}

#[test]
fn only_a_whole_tree_or_a_confirmed_absence_settles_what_is_stored() {
	assert_eq!(Load::of(&Read::Tree(decode(&stored(&[("a", "1")])))), Load::Settled);
	assert_eq!(Load::of(&Read::Absent), Load::Settled);
	assert_eq!(Load::of(&Read::Unreadable), Load::Unresolved(Error::Again));
	let whole = stored(&[("a", "1")]);
	assert_eq!(Load::of(&Read::Tree(decode(&whole[..whole.len() - 1]))), Load::Unresolved(Error::Io));
	assert_eq!(Load::of(&Read::Tree(decode(b"something else"))), Load::Unresolved(Error::Io));
}

#[test]
fn an_unresolved_load_answers_for_ordinary_keys_and_for_no_policy() {
	for error in [Error::Again, Error::Io] {
		let load = Load::Unresolved(error);
		assert_eq!(load.admits_read("system.name"), Ok(()));
		assert_eq!(load.admits_read("service.watchdog-ticks"), Ok(()));
		assert_eq!(load.admits_read("device.policy.0.5.0"), Err(error));
		assert_eq!(load.admits_read("service.restart.services"), Err(error));
		assert_eq!(load.admits_whole(), Err(error));
	}
	assert_eq!(Load::Settled.admits_read("device.policy.0.5.0"), Ok(()));
	assert_eq!(Load::Settled.admits_whole(), Ok(()));
}

#[test]
fn a_reload_waits_longer_each_time_up_to_a_cap() {
	let mut reload = Reload::new();
	assert!(reload.is_due(0));
	let mut now = 1000;
	let mut waited = Vec::new();
	for _ in 0..6 {
		reload.failed(now);
		let due = (now..).find(|at| reload.is_due(*at)).unwrap();
		waited.push(due - now);
		now = due;
	}
	assert_eq!(waited, [50, 100, 200, 400, 800, 800]);
	reload.settled();
	reload.failed(now);
	assert!(reload.is_due(now + RELOAD_FIRST) && !reload.is_due(now + RELOAD_FIRST - 1));
}
