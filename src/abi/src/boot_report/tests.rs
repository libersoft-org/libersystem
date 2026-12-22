use super::*;

#[test]
fn a_failure_reads_back_as_it_was_written() {
	for class in [FailureClass::Permanent, FailureClass::Transient] {
		let mut buffer = [0u8; FAILURE_BYTES];
		let length = write_failure(&mut buffer, class, b"SERVE", b"role never arrived");
		assert_eq!(read_failure(&buffer[..length]), Some((class, &b"SERVE: role never arrived"[..])));
	}
}

#[test]
fn a_long_reason_is_cut_and_keeps_its_class() {
	let mut buffer = [0u8; 40];
	let length = write_failure(&mut buffer, FailureClass::Transient, b"domain", &[b'x'; 200]);
	assert_eq!(length, 40);
	let (class, why) = read_failure(&buffer).expect("still a failure");
	assert_eq!(class, FailureClass::Transient);
	assert!(why.starts_with(b"domain: xxx"));
}

#[test]
fn only_a_whole_failure_is_one() {
	assert_eq!(read_failure(b"LogService: online"), None);
	assert_eq!(read_failure(b"BOOTFAIL"), None);
	assert_eq!(read_failure(b"BOOTFAIL SERVE: role never arrived"), None, "a class is part of the message");
	assert_eq!(read_failure(b"BOOTFAIL permanently broken: x"), None);
	assert_eq!(read_failure(b"BOOTFAILpermanent x: y"), None);
}
