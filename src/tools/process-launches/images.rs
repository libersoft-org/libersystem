//! THE SMALLEST IMAGES THE LOADER TAKES: a program that needs nothing, one that needs libraries and says so in its identity
//! record, and a library.

const TARGET: &str = if cfg!(target_arch = "x86_64") {
	"x86_64-unknown-none"
} else if cfg!(target_arch = "aarch64") {
	"aarch64-unknown-none"
} else {
	"riscv64gc-unknown-none-elf"
};

/// The record an image carries: what it is, and the digest of every provider it was built against.
fn record(kind: &str, artifact: &str, providers: &[(&str, [u8; 32])]) -> Vec<u8> {
	let mut text = format!("format=liber-image-identity-v2\nkind={kind}\nartifact={artifact}\npackage=services\nsource-sha256={}\ntarget={TARGET}\nprofile=release\nlanguage=rust\nrustc-commit={}\nrustflags=-C relocation-model=pic\nfeatures=none\n", "0".repeat(64), "0".repeat(40));
	for (name, digest) in providers {
		let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
		text.push_str(&format!("provider={name}:{digest}\n"));
	}
	text.into_bytes()
}

/// A program linked against nothing, which carries no record.
pub fn alone() -> Vec<u8> {
	image(2, None)
}

/// A program that needs `libraries`, each as it is on the volume, under the name `artifact`.
pub fn program(artifact: &str, libraries: &[(&str, &[u8])]) -> Vec<u8> {
	linked("executable", artifact, libraries)
}

pub fn library(artifact: &str, libraries: &[(&str, &[u8])]) -> Vec<u8> {
	linked("library", artifact, libraries)
}

fn linked(kind: &str, artifact: &str, libraries: &[(&str, &[u8])]) -> Vec<u8> {
	let mut providers: Vec<(&str, [u8; 32])> = libraries.iter().map(|(name, bytes)| (*name, bootproto::sha256::digest(bootproto::elf::Elf::parse(bytes).unwrap().liber_identity_note().unwrap()))).collect();
	providers.sort();
	let needed: Vec<&str> = providers.iter().map(|(name, _)| *name).collect();
	image(3, Some((record(kind, artifact, &providers), &needed)))
}

// ONE SEGMENT OVER THE WHOLE FILE, so an address in it is an offset: the headers, then the names it needs, its dynamic
// table, the record and the section names.
fn image(kind: u16, linked: Option<(Vec<u8>, &[&str])>) -> Vec<u8> {
	const HEADER: usize = 64;
	const SEGMENT: usize = 56;
	const NAMES: &[u8] = b"\0.note.liber.identity\0.shstrtab\0";
	let mut body: Vec<u8> = Vec::new();
	let start = HEADER + 2 * SEGMENT;
	let (mut dynamic, mut sections) = ((0, 0), None);
	if let Some((record, needed)) = &linked {
		let mut strings = vec![0u8];
		let mut table: Vec<(i64, u64)> = Vec::new();
		for name in needed.iter() {
			table.push((bootproto::elf::DT_NEEDED, strings.len() as u64));
			strings.extend_from_slice(format!("{name}.lslib\0").as_bytes());
		}
		table.extend([(bootproto::elf::DT_STRTAB, start as u64), (bootproto::elf::DT_STRSZ, strings.len() as u64), (0, 0)]);
		body.extend_from_slice(&strings);
		body.resize(body.len().next_multiple_of(8), 0);
		dynamic = (start + body.len(), table.len() * 16);
		for (tag, value) in table {
			body.extend_from_slice(&tag.to_le_bytes());
			body.extend_from_slice(&value.to_le_bytes());
		}
		let note = start + body.len();
		for word in [6, record.len() as u32, 1] {
			body.extend_from_slice(&word.to_le_bytes());
		}
		body.extend_from_slice(b"LIBER\0\0\0");
		body.extend_from_slice(record);
		body.resize(body.len().next_multiple_of(4), 0);
		let note = (note, start + body.len() - note);
		let names = start + body.len();
		body.extend_from_slice(NAMES);
		body.resize(body.len().next_multiple_of(8), 0);
		sections = Some((start + body.len(), note, names));
		body.extend_from_slice(&[0u8; 64]);
		for (name, kind, flags, at, length) in [(1u32, 7u32, 2u64, note.0, note.1), (23, 3, 0, names, NAMES.len())] {
			body.extend_from_slice(&name.to_le_bytes());
			body.extend_from_slice(&kind.to_le_bytes());
			for word in [flags, at as u64, at as u64, length as u64, 0, 1, 0] {
				body.extend_from_slice(&word.to_le_bytes());
			}
		}
	} else {
		body.extend_from_slice(&[0x90; 16]);
	}
	let whole = start + body.len();
	let mut out: Vec<u8> = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
	out.extend_from_slice(&kind.to_le_bytes());
	out.extend_from_slice(&bootproto::elf::expected_machine().to_le_bytes());
	out.extend_from_slice(&1u32.to_le_bytes());
	for word in [start as u64, HEADER as u64, sections.map_or(0, |(at, _, _)| at as u64)] {
		out.extend_from_slice(&word.to_le_bytes());
	}
	out.extend_from_slice(&0u32.to_le_bytes());
	let segments = if linked.is_some() { 2 } else { 1 };
	let count = if sections.is_some() { 3 } else { 0 };
	for half in [HEADER as u16, SEGMENT as u16, segments, 64, count, count.saturating_sub(1)] {
		out.extend_from_slice(&half.to_le_bytes());
	}
	for (kind, at, length) in [(bootproto::elf::PT_LOAD, 0, whole), (bootproto::elf::PT_DYNAMIC, dynamic.0, dynamic.1)] {
		out.extend_from_slice(&kind.to_le_bytes());
		out.extend_from_slice(&5u32.to_le_bytes());
		for word in [at as u64, at as u64, at as u64, length as u64, length as u64, 1] {
			out.extend_from_slice(&word.to_le_bytes());
		}
	}
	out.extend_from_slice(&body);
	out
}
