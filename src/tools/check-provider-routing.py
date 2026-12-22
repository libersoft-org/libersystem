#!/usr/bin/env python3
"""What ServiceManager, StorageService and DeviceManager must agree on about the machine's disks, taken from the
three programs' own source and run against each other without a guest: the message that hands the disks over, the table
that classifies them, and the message that says which one the system volume is served from.

What ServiceManager then does with the table - which disk fills which media volume, what an excluded controller changes
and what becomes of a connection nobody took - is `check-service-supervision.py`'s, which runs the whole program."""
from pathlib import Path
import os
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]


def item(source: str, start: str) -> str:
    begin = source.index(start)
    brace = source.index("{", begin)
    depth = 1
    end = brace + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    return source[begin:end]


def between(source: str, start: str, end: str) -> str:
    begin = source.index(start)
    return source[begin : source.index(end, begin)]


FIXTURE = r'''
extern crate alloc;
#[allow(dead_code)] #[path = "BOOT_REPORT"] mod boot_report;
use boot_report::{FailureClass as Class, read_failure};
use std::{marker::PhantomData, sync::atomic::{AtomicBool, Ordering}};
static FAIL_ALLOCATION: AtomicBool = AtomicBool::new(false);
struct Allocator;
unsafe impl std::alloc::GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        if FAIL_ALLOCATION.swap(false, Ordering::Relaxed) { std::ptr::null_mut() }
        else { unsafe { std::alloc::System.alloc(layout) } }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        if FAIL_ALLOCATION.swap(false, Ordering::Relaxed) { std::ptr::null_mut() }
        else { unsafe { std::alloc::System.realloc(ptr, layout, size) } }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) { unsafe { std::alloc::System.dealloc(ptr, layout) } }
}
#[global_allocator] static ALLOCATOR: Allocator = Allocator;
mod rt { pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024; pub use crate::boot_report::FailureClass; }

// ---- ServiceManager's side ----
#[derive(Clone, PartialEq, Eq, Debug)]
STARTFAILURE
#[derive(Clone, PartialEq, Eq, Debug)]
REPORT
READREPORT
NAMES
struct Message { bytes: Vec<u8>, handle: u64 }
impl Message { fn new(bytes: &[u8], handle: u64) -> Message { Message { bytes: bytes.to_vec(), handle } } }
enum Fill { Send(Vec<Message>) }
#[derive(Default)] struct Boot { in_memory: bool, live_volume: u64, root: [u64; 3] }
#[derive(Default)] struct Out { posted: Vec<Vec<u8>> }
impl Out { fn post(&mut self, _: u64, bytes: &[u8], _: u64, _: u64) { self.posted.push(bytes.to_vec()); } }
#[derive(Default)] struct Set;
impl Set { fn at(&self, _: &[u8]) -> Option<(u32, u64)> { Some((0, 77)) } }
#[derive(Default)] struct Supervisor { probes: Vec<u64>, boot: Boot, formats: Vec<u8>, out: Out, set: Set }
impl Supervisor {
SYSTEM_DISK
ANNOUNCE
}
SERVED_PROBE
FORMAT_TABLE

// ---- StorageService's side ----
FORMATS
REPORTS
MATCHER
// How many probes it reads after a hand-off, and which volume it was told to serve.
fn announced(buf: &[u8]) -> usize {
    let len = buf.len();
    if buf.starts_with(b"LIVEVOL") { LIVE_COUNT expected } else { BLOCK_COUNT expected }
}
// The stand-in media: 11 and 13 are LiberFS volumes with one identity, 12 and 22 with another, 40 is a FAT medium, and
// nothing else is recognised.
fn classify_block(chan: u64) -> u8 { match chan { 11 | 12 | 13 => FORMAT_LIBERFS, 40 => FORMAT_FAT, _ => FORMAT_UNKNOWN } }
fn produced(probes: &[u64], serving: u64) -> Vec<u8> {
    let probe_count = probes.len(); let mut block_formats = Vec::new();
    PRODUCED
    block_formats
}
struct ChannelBlockDevice;
struct LiberFs<T> { uuid: [u8; 16], device: PhantomData<T> }
impl<T> LiberFs<T> { fn uuid(&self) -> [u8; 16] { self.uuid } }
#[derive(Clone, Copy)]
enum RootMountError { Missing, Ambiguous }
fn mount_system_volume(channel: u64, _say: bool) -> Option<LiberFs<ChannelBlockDevice>> {
    let id = match channel { 11 | 13 => 1, 12 | 22 => 2, _ => return None };
    Some(LiberFs { uuid: [id; 16], device: PhantomData })
}

// ---- DeviceManager's side ----
IDENTITY
use driver_binding::{BindingId, SystemRoot};

// The disks as they are handed over, from one program's words to the other's count.
fn check_hand_off() {
    for live_volume in [0, 9] {
        for count in [0u64, 1, 218, 219, 220, 256] {
            let probes: Vec<u64> = (1..=count).collect();
            let boot = Boot { in_memory: live_volume != 0, live_volume, root: [1, u64::from_le_bytes([2; 8]), u64::from_le_bytes([3; 8])] };
            let mut supervisor = Supervisor { probes: probes.clone(), boot, ..Default::default() };
            let Fill::Send(messages) = supervisor.system_disk(b"BLOCK");
            assert_eq!(announced(&messages[0].bytes), count as usize, "the count one program writes is the count the other reads");
            assert_eq!(messages[0].handle, live_volume);
            assert!(messages[1..].iter().all(|message| message.bytes == b"PROBE"));
            assert_eq!(messages[1..].iter().map(|message| message.handle).collect::<Vec<_>>(), probes);
            if live_volume == 0 {
                let sent = &messages[0].bytes;
                assert_eq!((&sent[..5], &sent[13..21], &sent[21..29]), (&b"BLOCK"[..], &[2u8; 8][..], &[3u8; 8][..]), "the chosen volume's identity");
            }
        }
    }
}

// One report of the storage instance's, as the supervisor reads it.
fn read(report: &[u8], probed: usize, in_memory: bool) -> Result<Vec<u8>, &'static str> {
    match read_report(report, b"storage_service") {
        Report::Online { text, rest } => {
            assert_eq!(text, b"StorageService: online (vol://system)");
            format_table(rest, probed, in_memory)
        }
        other => panic!("the report is not one: {other:?}"),
    }
}
fn told(formats: &[u8], in_memory: bool, devices: &[BindingId]) -> SystemRoot {
    let mut supervisor = Supervisor { formats: formats.to_vec(), boot: Boot { in_memory, ..Default::default() }, ..Default::default() };
    supervisor.announce_system_root();
    assert!(supervisor.out.posted.len() <= 1, "the root is said once");
    let mut root = SystemRoot::Unknown;
    for message in &supervisor.out.posted { root.resolve(message.strip_prefix(SystemRoot::TAG).unwrap(), devices); }
    root
}

fn check_table() {
    for count in [0usize, 1, 218, 219, 220, 256] {
        let formats: Vec<u8> = (0..count).map(|at| (at % 5) as u8).collect();
        let report = storage_bootstrap_report(b"system", false, &formats).unwrap();
        assert_eq!(read(&report, count, false), Ok(formats), "a table of {count} arrives whole");
        assert!(read(&report, count + 1, false).is_err(), "an incomplete table must be refused");
        assert!(count == 0 || read(&report, count - 1, false).is_err(), "a surplus must be refused");
    }
    assert!(read(&storage_bootstrap_report(b"system", false, &[4, 0, 6]).unwrap(), 3, false).is_err(), "an unknown format code must be refused");
    // Two disks cannot both serve one volume, and none serves one built in memory.
    for (formats, in_memory) in [(&[5, 0, 5][..], false), (&[5][..], true), (&[4, 5][..], true)] {
        assert!(read(&storage_bootstrap_report(b"system", false, formats).unwrap(), formats.len(), in_memory).is_err(), "a served marker that cannot be true must be refused");
    }
    FAIL_ALLOCATION.store(true, Ordering::Relaxed);
    assert!(storage_bootstrap_report(b"system", false, &[4]).is_err());
}

// THE DISK `vol://system` IS SERVED FROM, from the storage instance's table to the device that refuses policy.
fn check_served() {
    // The served disk is marked and every other LiberFS disk is not; a position without a connection is neither.
    assert_eq!(produced(&[40, 0, 12, 11], 12), [FORMAT_FAT, FORMAT_UNKNOWN, FORMAT_SERVED, FORMAT_LIBERFS]);
    assert_eq!(produced(&[0, 11], 0), [FORMAT_UNKNOWN, FORMAT_LIBERFS], "no probe is served where nothing was mounted through one");
    let devices = [BindingId::new(0, 4, 0, 1), BindingId::new(0, 5, 0, 2), BindingId::new(0, 6, 0, 3)];
    let whole = |probes: &[u64], serving: u64| {
        let report = storage_bootstrap_report(b"system", false, &produced(probes, serving)).unwrap();
        told(&read(&report, probes.len(), false).unwrap(), false, &devices)
    };
    assert_eq!(whole(&[40, 0, 12], 12), SystemRoot::Disk(devices[2]), "the disk the volume is served from is the one that refuses policy");
    assert_eq!(whole(&[12, 11, 40], 12), SystemRoot::Disk(devices[0]));
    // A disk boot whose table names no served disk says nothing, and that is not read as a volume in memory.
    for formats in [&[][..], &[1][..], &[4, 1, 0][..]] {
        assert_eq!(told(formats, false, &devices), SystemRoot::Unknown, "a missing marker cannot clear protection");
    }
    // A LIVE BOOT WITH DISKS ATTACHED says the root is memory, whatever their formats are.
    assert_eq!(told(&[1, 4], true, &devices), SystemRoot::Memory);
    // A position DeviceManager never handed over names nothing.
    assert_eq!(told(&[0, 0, 0, 5], false, &devices), SystemRoot::Unknown);
}

fn check_identity() {
    assert_eq!(mount_by_uuid(11, &[11, 12], Some([2; 16])).ok().unwrap().1, 12);
    assert_eq!(mount_by_uuid(11, &[0, 0, 0, 0, 12], Some([2; 16])).ok().unwrap().1, 12);
    // The primary is already represented in probes; it must not count twice.
    assert_eq!(mount_by_uuid(11, &[11, 12], Some([1; 16])).ok().unwrap().1, 11);
    assert!(matches!(mount_by_uuid(11, &[11, 13], Some([1; 16])), Err(RootMountError::Ambiguous)), "two volumes with one identity are ambiguous");
    assert!(matches!(mount_by_uuid(11, &[11, 12], Some([3; 16])), Err(RootMountError::Missing)));
    assert_eq!(mount_by_uuid(11, &[], Some([1; 16])).ok().unwrap().1, 11);
}

fn main() {
    check_hand_off();
    check_table();
    check_served();
    check_identity();
}
'''


def main() -> None:
    storage = (ROOT / "src/user/services/storage/src/service.rs").read_text()
    manager = ROOT / "src/user/services/core/src/service_manager"
    phase = (manager / "phase.rs").read_text()
    roles = (manager / "roles.rs").read_text()
    reports = (ROOT / "src/user/services/logic/src/start_failure.rs").read_text()
    binding = (ROOT / "src/user/libs/driver/binding/src/lib.rs").read_text()
    # ONE TABLE, TWO PROGRAMS: the codes the supervisor reads are the ones the storage instance writes.
    codes = [dict(re.findall(r"^const (FORMAT_\w+): u8 = (\d+);$", text, re.M)) for text in (storage, phase)]
    if not codes[1] or any(codes[0].get(name) != value for name, value in codes[1].items()):
        raise SystemExit(f"provider-routing: the two format tables disagree: {codes}")
    # What names a disk to DeviceManager, and what DeviceManager makes of it.
    derived = "#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]\n"
    constants = "\n".join(re.findall(r"^const SYSTEM_ROOT_\w+: u8 = \d+;$", binding, re.M))
    identity = "\n".join(["mod driver_binding {", derived + item(binding, "pub struct BindingId {"), item(binding, "impl BindingId {"), derived + item(binding, "pub enum SystemRoot {"), constants, item(binding, "impl SystemRoot {"), "}"])
    source = FIXTURE
    for name, text in [
        ("BOOT_REPORT", str(ROOT / "src/abi/src/boot_report.rs")),
        ("STARTFAILURE", item(reports, "pub struct StartFailure {")),
        ("READREPORT", item(reports, "pub fn read_report")),
        ("REPORTS", item(storage, "fn storage_bootstrap_report(")),
        ("REPORT", item(reports, "pub enum Report<")),
        ("NAMES", item(reports, "fn names(")),
        ("SYSTEM_DISK", item(roles, "fn system_disk(")),
        ("ANNOUNCE", item(phase, "fn announce_system_root(")),
        ("SERVED_PROBE", item(phase, "fn served_probe(")),
        ("FORMAT_TABLE", item(phase, "fn format_table(")),
        ("FORMATS", "\n".join(f"const {name}: u8 = {value};" for name, value in codes[0].items())),
        ("MATCHER", item(storage, "fn mount_by_uuid(")),
        ("LIVE_COUNT", between(storage, "let expected = if len == 11", "let probes =")),
        ("BLOCK_COUNT", between(storage, "let expected = if len >= 33", "let probes =")),
        ("PRODUCED", item(storage, "for probe in probes[..probe_count].iter()")),
        ("IDENTITY", identity),
    ]:
        # A WHOLE WORD, ONCE: what is put in has words of its own.
        source, count = re.subn(rf"\b{name}\b", lambda _: text, source, count=1)
        if count != 1:
            raise SystemExit(f"provider-routing: the fixture has no place for {name}")
    rustc = os.environ.get("RUSTC", "rustc")
    refused = [
        # (what is wrong, what is replaced, with what, what the check says)
        ("the hand-off's count is one byte", "message.extend_from_slice(&(probes.len() as u32).to_le_bytes());", "message.push(probes.len() as u8);", "the count one program writes is the count the other reads"),
        ("an incomplete table is taken", "if table.len() != probed", "if false", "an incomplete table must be refused"),
        ("an unknown format is taken", "if table.iter().any(|format| *format > FORMAT_SERVED)", "if false", "an unknown format code must be refused"),
        ("a served marker that cannot be true is taken", "if served > usize::from(!in_memory)", "if false", "a served marker that cannot be true must be refused"),
        ("the served disk is reported as any other", "serving != 0 { FORMAT_SERVED }", "serving != 0 { FORMAT_LIBERFS }", "panicked at"),
        ("the root is announced one position off", "disk_message(probe as u32)", "disk_message(probe as u32 + 1)", "the disk the volume is served from is the one that refuses policy"),
        ("the first volume of two with one identity is taken", "if selected.is_some()", "if false", "two volumes with one identity are ambiguous"),
    ]
    with tempfile.TemporaryDirectory(prefix="provider-routing-") as folder:
        rust = Path(folder) / "main.rs"
        binary = Path(folder) / "routing"
        for label, old, new, said in [("production", "", "", None)] + refused:
            if old and source.count(old) != 1:
                raise SystemExit(f"provider-routing: `{old}` is not in the source once")
            rust.write_text(source.replace(old, new) if old else source)
            built = subprocess.run([rustc, "--edition=2024", str(rust), "-o", str(binary)], capture_output=True, text=True)
            if built.returncode:
                raise SystemExit(f"provider-routing: {label} did not compile:\n{built.stderr}")
            ran = subprocess.run([str(binary)], capture_output=True, text=True)
            if (ran.returncode == 0) != (said is None) or (said is not None and said not in ran.stderr):
                raise SystemExit(f"provider-routing: {label} gave the wrong verdict:\n{ran.stderr}")
    print(f"provider-routing: the disks are handed over, classified and named alike by the three programs, at 0/1/218/219/220/256 probes and on both kinds of boot; {len(refused)} faults refused")


if __name__ == "__main__":
    main()
