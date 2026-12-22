use super::*;

tagged_test!(imgview_interactions, [Imgview, Image, Display, Input, Process, Service, Storage], id = "kernel.applications.imgview_interactions", covers = ["bin.imgview", "display-proto", "input-proto", "pix", "surface"]);
fn imgview_interactions() {
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let imgview_elf = program_elf(&package, volume, b"imgview").expect("imgview tool");
	let source = pix::RgbaImage::new(2, 2, alloc::vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255]).expect("source image");
	let source_bmp = bmp::encode_rgba(&source).expect("encode source BMP");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	let media_image = fat16_image(&[(*b"SOURCE  BMP", source_bmp.as_slice())], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);
	run_imgview_harness_with_exit(imgview_elf, b"vol://media/SOURCE.BMP", &viewer_surface(&source), &mut system, &mut media, ImgviewExit::ZoomAndHold);
	run_imgview_harness_with_exit(imgview_elf, b"vol://media/SOURCE.BMP", &viewer_surface(&source), &mut system, &mut media, ImgviewExit::KeyEscape);
	run_imgview_harness_with_exit(imgview_elf, b"vol://media/SOURCE.BMP", &viewer_surface(&source), &mut system, &mut media, ImgviewExit::RawEscape);
	// THE TWO SHAPES CTRL+C ARRIVES IN, and the viewer has to close its surface on both: a byte on
	// the tty when the terminal is not holding it as a foreground job, and a signal when it is.
	run_imgview_harness_with_exit(imgview_elf, b"vol://media/SOURCE.BMP", &viewer_surface(&source), &mut system, &mut media, ImgviewExit::RawInterrupt);
	run_imgview_harness_with_exit(imgview_elf, b"vol://media/SOURCE.BMP", &viewer_surface(&source), &mut system, &mut media, ImgviewExit::CaughtInterrupt);
}

// The licoview and licoedit harnesses that stood here are gone, and their coverage moved to
// `harness/scenarios/terminal-lifecycle.toml`, which takes all three terminal applications
// through the same life against a real terminal rather than a synthetic one. The scenario is
// exercised on every target, not only the one a persistent instance runs on:
// `./lab.sh scenario-cold aarch64 harness/scenarios/terminal-lifecycle.toml` passes, and the riscv64
// form with it, so nothing narrowed when they were removed.
//
// The `lico` harness below stays, deliberately. This item asks for one focused cold end-to-end
// sample rather than every fast scenario duplicated in the kernel image, and this is it: it is
// the richest of the three, and it keeps the whole path - package, loader, services, terminal -
// covered by something that boots cold in the kernel suite and needs no development profile.

tagged_test!(lico_switches_panels_and_restores_the_terminal, [Lico, Process, Service, Storage], id = "kernel.applications.lico_switches_panels_and_restores_the_terminal", covers = ["bin.lico", "keys", "lico"]);
fn lico_switches_panels_and_restores_the_terminal() {
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let lico_elf = program_elf(&package, volume, b"lico").expect("lico tool");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	run_lico_harness(lico_elf, &mut system);
}

tagged_test!(lico_restores_the_terminal_when_it_is_interrupted, [Lico, Process, Service, Storage], id = "kernel.applications.lico_restores_the_terminal_when_it_is_interrupted", covers = ["bin.lico", "keys", "lico"]);
fn lico_restores_the_terminal_when_it_is_interrupted() {
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let lico_elf = program_elf(&package, volume, b"lico").expect("lico tool");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	run_lico_interrupt_harness(lico_elf, &mut system);
}

tagged_test!(licoedit_publishes_what_was_typed_through_the_transactional_writer, [Lico, Process, Service, Storage, Filesystem], id = "kernel.applications.licoedit_publishes_what_was_typed_through_the_transactional_writer", covers = ["bin.licoedit", "lico", "libermemfs", "storage", "volume-client"]);
fn licoedit_publishes_what_was_typed_through_the_transactional_writer() {
	// THE SAVE, END TO END, WHICH NOTHING HAD EVER RUN.
	//
	// `licoedit` publishes through the transactional writer: staged in the service, visible under
	// the file's name only at `commit`, so an editor that dies half way leaves the file as it was.
	// That is the right design and it was never exercised - the terminal-lifecycle scenario opens
	// the editor and leaves with `F10` - which is how the writer could be broken for every program
	// in the system, by an argument-register mismatch in the client stub, and stay broken.
	//
	// The refusing half of the same path is covered by the manager's copy onto a full volume. This
	// is the half that has to WORK: bytes typed at the terminal reach the medium under the name
	// they were typed into.
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let editor_elf = program_elf(&package, volume, b"licoedit").expect("licoedit tool");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	let mut scratch = StorageHarness::start_memory(storage_elf, b"TMPVOL", 16 * 1024);
	assert!(scratch.write(b"vol://tmp/note.txt", b"before", 0x7b01), "the file starts with something to replace");

	let (terminal, terminal_child) = object::channel::Channel::create();
	let process = spawn_terminal_app_on(editor_elf, terminal_child, b"SELECTED_FILE", b"vol://tmp/note.txt", &mut system, b"vol://tmp", &mut [(b"TMP", &mut scratch)]);

	// Wait for the file to be on the screen, which is the editor saying it read the volume.
	let mut opened = false;
	for _ in 0..200_000 {
		system.pump();
		scratch.pump();
		while let Ok(message) = terminal.recv() {
			opened |= message.bytes.windows(b"before".len()).any(|window| window == b"before");
		}
		if opened {
			break;
		}
	}
	assert!(opened, "licoedit opens the file it was launched over");

	// Type at the end of the line, then `^S`. The cursor starts at the beginning, so `End` first -
	// this is about the SAVE, and a test that typed into the middle would be about the buffer.
	lico_type(&terminal, b"\x1b[F");
	lico_type(&terminal, b" and after");
	lico_type(&terminal, b"\x13");
	let saved = lico_await(&terminal, b"saved", &mut [&mut system, &mut scratch]);
	assert!(saved.is_some(), "the editor reports the save");

	// AND THE BYTES ARE ON THE VOLUME, read back through the service rather than believed from the
	// status line. `^S` says "saved" from the moment the commit returns, so a commit that published
	// nothing would say exactly the same thing.
	lico_type(&terminal, b"\x1b[21~");
	for _ in 0..200_000 {
		system.pump();
		scratch.pump();
		while terminal.recv().is_ok() {}
		if process.is_terminated() {
			break;
		}
	}
	assert!(process.is_terminated(), "licoedit exits on F10");
	assert_eq!(scratch.open(b"vol://tmp/note.txt", 0x7b02), Some(b"before and after".to_vec()), "what was typed is what the volume holds");
}

tagged_test!(lico_exits_on_a_pointer_press_delivered_by_the_real_console, [Lico, Process, Service, Storage, Console, Display, Mouse], id = "kernel.applications.lico_exits_on_a_pointer_press_delivered_by_the_real_console", covers = ["bin.lico", "keys", "lico", "term"]);
fn lico_exits_on_a_pointer_press_delivered_by_the_real_console() {
	// THE POINTER EXITS, THROUGH THE TERMINAL THAT MAKES THE REPORTS.
	//
	// The other `lico` tests hand the program a plain channel and write escape sequences into it by
	// hand, which measures the program's decoder against the test's own idea of the encoding. A
	// mouse report is not the test's to invent: ConsoleService builds it from a raw device event,
	// the grid geometry, and the mouse modes the program asked for by printing them - and if the
	// console's cell arithmetic and the program's disagree by one, every click lands on the wrong
	// control while both halves pass their own tests.
	//
	// So there is no escape sequence anywhere below. What goes in is what the pointer driver sends:
	// a position over the normalized span and a button bit. Everything from there to `lico`'s input
	// is the real path, which is also what makes this the test that proves the program ever enabled
	// tracking at all - the console reports NOTHING to a program that did not.
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	// `lico`'s layout is fixed at 80 columns and puts its function-key row at cell row 20, so the
	// grid has to be at least that. 80x24 at the console's 8x16 font is 640x384.
	const COLS: usize = 80;
	const ROWS: usize = 24;
	// The clickable function-key row, and the two labels on it this test presses. `lico` divides
	// the row into nine-column slots over the keys 1, 3, 4, 5, 6, 7, 8, 9, 10 - so slot 8 is F10
	// (exit) and slot 7 is F9 (the menu). Named by CELL, which is what a mouse report carries.
	const FKEY_ROW: usize = 20;
	const F10_COLUMN: usize = 75;
	const F9_COLUMN: usize = 67;

	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let lico_elf = program_elf(&package, volume, b"lico").expect("lico tool");
	let display_elf = program_elf(&package, volume, b"display_service").expect("display service");
	let console_elf = program_elf(&package, volume, b"console_service").expect("console service");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	let mut console = ConsoleHarness::start(display_elf, console_elf, COLS, ROWS);

	// FIRST: THE FUNCTION-KEY ROW. `lico` on VT 1, holding the channel a program holds.
	let program = console.program.clone();
	let process = spawn_lico_on(lico_elf, program, &mut system, b"vol://system", &mut []);
	assert!(console.settle(&mut system), "lico draws its first frame on the real terminal");

	// A press inside the panel, which moves the selection and must NOT end anything. It is the
	// control for the two that follow: without it, a test where every click exits would pass.
	console.click(&mut system, 10, 6);
	assert!(!process.is_terminated(), "a press inside the panel does not end the program");

	console.click(&mut system, F10_COLUMN, FKEY_ROW);
	for _ in 0..2_000 {
		system.pump();
		console.pump();
		if process.is_terminated() {
			break;
		}
	}
	assert!(process.is_terminated(), "a press on the F10 label exits");

	// SECOND: THE MENU'S OWN QUIT, opened by pointer and chosen by pointer. A separate instance,
	// because the first one is gone - and this is the exit that goes through two clicks, so a
	// console that reported only the first press in a session would be caught here.
	let program = console.program.clone();
	let menu = spawn_lico_on(lico_elf, program, &mut system, b"vol://system", &mut []);
	assert!(console.settle(&mut system), "the second instance draws");
	console.click(&mut system, F9_COLUMN, FKEY_ROW);
	assert!(!menu.is_terminated(), "opening the menu by pointer does not end the program");
	// `Quit` is the thirteenth row of the menu, drawn from cell row 3 - so cell row 15.
	console.click(&mut system, 10, 15);
	for _ in 0..2_000 {
		system.pump();
		console.pump();
		if menu.is_terminated() {
			break;
		}
	}
	assert!(menu.is_terminated(), "a press on the menu's Quit row exits");
}

tagged_test!(lico_names_a_full_volume_when_a_copy_runs_out_of_room, [Lico, Process, Service, Storage, Filesystem], id = "kernel.applications.lico_names_a_full_volume_when_a_copy_runs_out_of_room", covers = ["bin.lico", "lico", "libermemfs", "storage", "volume-client"]);
fn lico_names_a_full_volume_when_a_copy_runs_out_of_room() {
	// THE CASE THAT NEEDS TWO WRITABLE VOLUMES, and could not be written until there were two:
	// everything inside one volume shares its space, so a destination that runs out of room while
	// the source still has plenty only exists ACROSS a boundary.
	//
	// What it measures is the whole chain, one end to the other: a memory filesystem that knows it
	// is out of blocks, a service that puts the right word on the wire, and a file manager that
	// tells the person WHICH of the things that can go wrong went wrong. Each link dropped it
	// before this test - the service answered `again` and the manager counted refusals without
	// keeping a single one of their reasons - and each of the three looks identical from the two
	// others' side.
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let lico_elf = program_elf(&package, volume, b"lico").expect("lico tool");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);

	// The source, with room to spare, and a destination that holds one of the two files on it.
	//
	// `small.txt` is deliberately larger than `WRITER_CHUNK`, so the copy that SUCCEEDS spans more
	// than one request and covers the chunking loop; `big.txt` is larger than the whole destination.
	let mut source = StorageHarness::start_memory(storage_elf, b"RAMVOL", 64 * 1024);
	assert!(source.write(b"vol://ram/big.txt", &alloc::vec![b'b'; 16 * 1024], 0x7a01), "the source volume takes the file that will not fit");
	assert!(source.write(b"vol://ram/small.txt", &alloc::vec![b's'; 6 * 1024], 0x7a06), "and the one that will");
	let mut destination = StorageHarness::start_memory(storage_elf, b"TMPVOL", 16 * 1024);
	assert!(destination.write(b"vol://tmp/keep.txt", b"keep me", 0x7a02), "the destination starts with a file of its own");

	let (process, terminal, initial) = {
		let (process, terminal, output) = start_lico_with(lico_elf, &mut system, b"vol://ram", &mut [(b"RAM", &mut source), (b"TMP", &mut destination)]);
		let initial: alloc::vec::Vec<u8> = output.iter().flat_map(|line| line.iter().copied()).collect();
		(process, terminal, initial)
	};
	assert!(initial.windows(b">vol://ram".len()).any(|window| window == b">vol://ram"), "the panel opens on the granted source volume");
	assert!(initial.windows(b"big.txt".len()).any(|window| window == b"big.txt"), "and lists the file to be copied");

	// FIRST THE COPY THAT WORKS, because a suite that only ever saw a refusal would pass with the
	// whole path broken - which is the state this case was written in.
	//
	// Tag by NAME rather than by cursor position, for the same reason the delete case does: the
	// test should not depend on where the cursor landed or how the panel is sorted. F5 opens the
	// copy prompt pre-filled with the OTHER panel's directory - the same volume here, so it is
	// erased before the destination is typed.
	let copy_to_tmp = |terminal: &alloc::sync::Arc<object::channel::Channel>, name: &[u8]| {
		lico_type(terminal, b"+");
		lico_type(terminal, name);
		lico_type(terminal, b"\r");
		lico_type(terminal, b"\x1b[15~");
		for _ in 0..40 {
			lico_type(terminal, b"\x7f");
		}
		lico_type(terminal, b"vol://tmp");
		lico_type(terminal, b"\r");
	};

	copy_to_tmp(&terminal, b"small.txt");
	let done = lico_await(&terminal, b" refused", &mut [&mut system, &mut source, &mut destination]).expect("the first copy job reaches its report");
	let done = done.rsplit(|byte| *byte == b'\n').next().unwrap_or(&done).to_vec();
	assert!(done.windows(b"1 done, 0 refused".len()).any(|window| window == b"1 done, 0 refused"), "a copy that fits is done rather than refused: {:?}", core::str::from_utf8(&done));

	// UNTAG IT AGAIN, or the second operation copies both.
	lico_type(&terminal, b"-");
	lico_type(&terminal, b"small.txt");
	lico_type(&terminal, b"\r");
	copy_to_tmp(&terminal, b"big.txt");

	// A DIFFERENT NEEDLE for the second job, because the status line STAYS on the screen: every
	// frame drawn after the first copy still carries "1 done, 0 refused", so waiting for the same
	// text again would match the answer to the previous question.
	let settled = lico_await(&terminal, b"1 refused", &mut [&mut system, &mut source, &mut destination]).expect("the copy job reaches its report");
	let report = settled.rsplit(|byte| *byte == b'\n').next().unwrap_or(&settled);
	assert!(report.windows(b"0 done, 1 refused".len()).any(|window| window == b"0 done, 1 refused"), "the copy is refused rather than reported done: {:?}", core::str::from_utf8(report));
	assert!(report.windows(b"the volume is full".len()).any(|window| window == b"the volume is full"), "and the report NAMES the reason a person can act on: {:?}", core::str::from_utf8(report));

	// Exit before reading the volumes back. `lico` holds the same channel ends this harness does,
	// so a query issued while it runs is a second speaker on one wire.
	lico_type(&terminal, b"\x1b[21~");
	for _ in 0..200_000 {
		system.pump();
		source.pump();
		destination.pump();
		while terminal.recv().is_ok() {}
		if process.is_terminated() {
			break;
		}
	}
	assert!(process.is_terminated(), "lico exits on F10");

	// WHAT THE REPORT PROMISED, CHECKED RATHER THAN TAKEN: nothing half-written under the
	// destination's name, and the file that was already there untouched. A copy that published a
	// partial file would be the worst outcome of the three, and it is the one the status line
	// cannot show.
	assert_eq!(destination.open(b"vol://tmp/small.txt", 0x7a07).map(|bytes| bytes.len()), Some(6 * 1024), "the copy that fitted is on the destination, whole");
	assert_eq!(destination.open(b"vol://tmp/big.txt", 0x7a03), None, "the refused copy left nothing under the destination name");
	assert_eq!(destination.open(b"vol://tmp/keep.txt", 0x7a04), Some(b"keep me".to_vec()), "and the file the destination already held is intact");
	assert_eq!(source.open(b"vol://ram/big.txt", 0x7a05).map(|bytes| bytes.len()), Some(16 * 1024), "the source is untouched");
}

tagged_test!(imgconv_cross_volume_and_failed_overwrite_preserve_destination, [Image, Service, Storage, Process, Filesystem], id = "kernel.applications.imgconv_cross_volume_and_failed_overwrite_preserve_destination", covers = ["bin.imgconv", "imgconv", "storage", "volume-client"]);
fn imgconv_cross_volume_and_failed_overwrite_preserve_destination() {
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let imgconv_elf = program_elf(&package, volume, b"imgconv").expect("imgconv tool");
	let imgview_elf = program_elf(&package, volume, b"imgview").expect("imgview tool");
	let source = pix::RgbaImage::new(2, 2, alloc::vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255]).expect("source image");
	let source_bmp = bmp::encode_rgba(&source).expect("encode source BMP");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);

	let media_image = fat16_image(&[(*b"SOURCE  BMP", source_bmp.as_slice())], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);
	let help = run_volume_tool(imgconv_elf, b"--help", &mut system, &mut media);
	assert!(help.starts_with(b"Usage: imgconv [options] <input> <output>\n\nOptions:\n"));
	assert!(help.windows(b"WebP  options: quality compression lossless lossy animation; defaults: mode=lossless compression=100".len()).any(|window| window == b"WebP  options: quality compression lossless lossy animation; defaults: mode=lossless compression=100"));
	let line = run_volume_tool(imgconv_elf, b"--quality 100 vol://media/SOURCE.BMP vol://system/CROSS.BMP", &mut system, &mut media);
	assert!(line.starts_with(b"imgconv: BMP 2x2 -> BMP 2x2 quality=100 bytes="));
	let converted = system.open(b"vol://system/CROSS.BMP", 0xc2055).expect("cross-volume BMP opens");
	assert_eq!(bmp::decode_rgba(&converted).expect("cross-volume BMP decodes"), source);
	run_imgview_help_harness(imgview_elf, &mut system, &mut media);
	run_imgview_harness(imgview_elf, b"vol://system/CROSS.BMP", &viewer_surface(&source), &mut system, &mut media);

	let transparent_png = include_bytes!("../../user/libs/image/png/tests/data/external-rgba16.png");
	let transparent = png::decode_rgba(transparent_png).expect("decode transparent viewer fixture");
	let animation_webp = include_bytes!("../../user/libs/image/webp/tests/data/external-animation.webp");
	let viewer_image = fat16_image(&[(*b"ALPHA   PNG", transparent_png.as_slice()), (*b"ANIM    WEB", animation_webp)], false);
	let mut viewer_media = StorageHarness::start(storage_elf, b"FATBLOCK", &viewer_image, viewer_image.len() as u64);
	run_imgview_harness(imgview_elf, b"vol://media/ALPHA.PNG", &viewer_surface(&transparent), &mut system, &mut viewer_media);
	let animation_first = webp::decode(animation_webp).expect("composited WebP frame 0");
	run_imgview_harness(imgview_elf, b"vol://media/ANIM.WEB", &viewer_surface(&animation_first), &mut system, &mut viewer_media);

	let collision_pixel = pix::RgbaImage::new(1, 1, alloc::vec![17, 34, 51, 255]).expect("TGA collision pixel");
	let mut collision_tga = tga::encode(&collision_pixel, tga::EncodeOptions { rle: false }).expect("encode TGA collision");
	collision_tga[0] = 10;
	collision_tga.splice(18..18, *b"0123456789");
	let classification_image = fat16_image(&[(*b"UNKNOWN BIN", b"not an image"), (*b"BAD     PNG", b"\x89PNG\r\n\x1a\n"), (*b"COLLIDE TGA", &collision_tga)], false);
	let mut classification_media = StorageHarness::start(storage_elf, b"FATBLOCK", &classification_image, classification_image.len() as u64);
	let unknown = run_volume_tool(imgconv_elf, b"vol://media/UNKNOWN.BIN vol://media/UNKNOWN.BMP", &mut system, &mut classification_media);
	assert_eq!(unknown, b"imgconv: unsupported image format\n");
	let corrupt = run_volume_tool(imgconv_elf, b"vol://media/BAD.PNG vol://media/BAD.BMP", &mut system, &mut classification_media);
	assert_eq!(corrupt, b"imgconv: invalid or corrupt image\n");
	let collision = run_volume_tool(imgconv_elf, b"vol://media/COLLIDE.TGA vol://media/COLLIDE.BMP", &mut system, &mut classification_media);
	assert!(collision.starts_with(b"imgconv: TGA 1x1 -> BMP 1x1 bytes="));
	let collision_output = classification_media.open(b"vol://media/COLLIDE.BMP", 0xc0111de).expect("collision output opens");
	assert_eq!(bmp::decode_rgba(&collision_output).expect("collision output decodes"), collision_pixel);
	run_imgview_harness(imgview_elf, b"vol://media/COLLIDE.TGA", &viewer_surface(&collision_pixel), &mut system, &mut classification_media);

	let line = run_volume_tool(imgconv_elf, b"--lossless --compression 50 vol://media/SOURCE.BMP vol://system/CROSSL.WEBP", &mut system, &mut media);
	assert!(line.starts_with(b"imgconv: BMP 2x2 -> WebP 2x2 mode=lossless compression=50 bytes="));
	let converted = system.open(b"vol://system/CROSSL.WEBP", 0xc2057).expect("cross-volume lossless WebP opens");
	assert_eq!(webp::decode(&converted).expect("cross-volume lossless WebP decodes"), source);

	let line = run_volume_tool(imgconv_elf, b"--lossy --quality 100 --compression 100 vol://media/SOURCE.BMP vol://system/CROSS.WEBP", &mut system, &mut media);
	assert!(line.starts_with(b"imgconv: BMP 2x2 -> WebP 2x2 mode=lossy quality=100 compression=100 bytes="));
	let converted = system.open(b"vol://system/CROSS.WEBP", 0xc2056).expect("cross-volume WebP opens");
	assert_eq!(&converted[..4], b"RIFF", "lossy WebP uses the canonical RIFF container");
	assert_eq!(&converted[8..12], b"WEBP", "lossy WebP uses the canonical WEBP form type");
	assert_eq!(&converted[12..16], b"VP8 ", "opaque lossy WebP uses a simple VP8 chunk");
	let decoded = webp::decode(&converted).expect("cross-volume lossy WebP decodes");
	assert_eq!((decoded.width, decoded.height), (source.width, source.height));
	// Lossy WebP is 4:2:0, so a 2x2 image carries exactly one chroma sample: the average of all
	// four pixels. These four average to neutral grey by construction, so the colour cannot
	// survive and asserting a bounded RGB error here asked for the arithmetically impossible -
	// which is what this assertion did, and why it had never passed. libwebp encodes the same
	// input to the same greys, so the encoder is right and the assertion was wrong.
	// Luma is full resolution and is what this size can carry, so that is what is bounded.
	let luma = |pixel: &[u8]| -> i64 { (16839 * i64::from(pixel[0]) + 33059 * i64::from(pixel[1]) + 6420 * i64::from(pixel[2]) + (16 << 16) + (1 << 15)) >> 16 };
	let squared_error: u64 = decoded.pixels.chunks_exact(4).zip(source.pixels.chunks_exact(4)).map(|(actual, expected)| (luma(actual) - luma(expected)).unsigned_abs().pow(2)).sum();
	assert!(squared_error <= u64::from(source.width) * u64::from(source.height) * 64, "governed 2x2 lossy WebP exceeds its bounded luma error");

	let previous = b"previous destination";
	let full_image = fat16_image(&[(*b"SOURCE  BMP", source_bmp.as_slice()), (*b"KEEP    BMP", previous)], true);
	let mut full_media = StorageHarness::start(storage_elf, b"FATBLOCK", &full_image, full_image.len() as u64);
	let failure = run_volume_tool(imgconv_elf, b"--force --resize 64x64 vol://media/SOURCE.BMP vol://media/KEEP.BMP", &mut system, &mut full_media);
	assert_eq!(failure, b"imgconv: cannot write output\n");
	assert_eq!(full_media.open(b"vol://media/KEEP.BMP", 0xfa11), Some(previous.to_vec()), "failed overwrite preserves the previous destination byte-for-byte");
}

tagged_test!(audioconv_writes_a_lossy_container_that_decodes_back, [Audio, Service, Storage, Process, Filesystem], id = "kernel.applications.audioconv_writes_a_lossy_container_that_decodes_back", covers = ["audioconv", "bin.audioconv", "ogg", "pcm", "vorbis"]);
fn audioconv_writes_a_lossy_container_that_decodes_back() {
	// The lossy row of the matrix, and a test OF ITS OWN rather than another conversion inside the
	// lossless one. The reason is the watchdog: that test already cost 681 seconds on riscv64 under
	// emulation, three quarters of the window in which a test must finish, and a fifth conversion
	// pushed it past. Two tests that each finish say more than one that is stopped, and the split is
	// along the line the milestone draws anyway - lossless round-trips sample-exactly, lossy does
	// not and is judged differently.
	//
	// WHAT IS COMPARED IS NOT THE SAMPLES. A lossy stream is judged by being a stream this tree's
	// own decoder accepts, at the shape that was asked for, long enough to be the track. A container
	// that parsed and decoded to nothing would pass a "does it parse" check and fail this one.
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let audioconv_elf = program_elf(&package, volume, b"audioconv").expect("audioconv tool");

	let samples = governed_audio_fixture(2_000);
	let source_wav = {
		let format = pcm::Format::new(8_000, 1).expect("the fixture rate is one `Format` names");
		let mut encoder = wav::encode::Encoder::new(pcm::encode::VecSink::new(1 << 20), format, wav::encode::Output::Pcm { bits: 16 }).expect("the fixture encoder starts");
		encoder.push(&samples).expect("the fixture encodes");
		encoder.finish().expect("the fixture closes").0.into_bytes()
	};
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	let media_image = fat16_image(&[(*b"SOURCE  WAV", source_wav.as_slice())], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);

	let line = run_volume_tool(audioconv_elf, b"vol://media/SOURCE.WAV vol://system/CROSS.OGG", &mut system, &mut media);
	assert!(line.starts_with(b"audioconv: WAV 8000Hz/1ch/2000fr -> Ogg Vorbis 8000Hz/1ch/2000fr duration=250ms bytes="), "unexpected report: {}", alloc::string::String::from_utf8_lossy(&line));
	let written = system.open(b"vol://system/CROSS.OGG", 0xaad12).expect("the cross-volume Ogg opens");
	let stream = vorbis::Vorbis::parse(&written).expect("the Ogg this encoder wrote is one this decoder reads");
	assert_eq!(stream.metadata().rate, 8_000);
	assert_eq!(stream.metadata().channels, 1);
	let mut decoded = alloc::vec::Vec::new();
	let read = stream.decoder().read_i16_le(2_000, &mut decoded).expect("the Ogg decodes");
	assert!(read > 1_500, "the Ogg decoded {read} frames of a two-thousand-frame track");

	// AND THE OTHER LOSSY CONTAINER. MPEG-1 Layer III names 32, 44.1 and 48 kHz and nothing else,
	// so the 8 kHz fixture has to be resampled on the way - which is the tool's own `--rate` rather
	// than something the encoder does quietly.
	let line = run_volume_tool(audioconv_elf, b"--rate 44100 vol://media/SOURCE.WAV vol://system/CROSS.MP3", &mut system, &mut media);
	assert!(line.starts_with(b"audioconv: WAV 8000Hz/1ch/2000fr -> MP3 44100Hz/1ch/11025fr duration=250ms bytes="), "unexpected report: {}", alloc::string::String::from_utf8_lossy(&line));
	let written = system.open(b"vol://system/CROSS.MP3", 0xaad14).expect("the cross-volume MP3 opens");
	let stream = mp3::Mp3::parse(&written).expect("the MP3 this encoder wrote is one this decoder reads");
	assert_eq!(stream.metadata().rate, 44_100);
	assert_eq!(stream.metadata().channels, 1);
	let mut decoded = alloc::vec::Vec::new();
	let read = stream.decoder().read_i16_le(11_025, &mut decoded).expect("the MP3 decodes");
	assert!(read > 8_000, "the MP3 decoded {read} frames of an eleven-thousand-frame track");

	// A RATE THE FORMAT CANNOT CARRY IS REFUSED, and nothing is written. Resampling to whatever the
	// encoder could manage would be changing the audio without being asked.
	let refused = run_volume_tool(audioconv_elf, b"vol://media/SOURCE.WAV vol://system/RATE.MP3", &mut system, &mut media);
	assert_eq!(refused, b"audioconv: the output format does not support that option or sample rate\n");
	assert_eq!(system.open(b"vol://system/RATE.MP3", 0xaad15), None, "a refused rate still created its destination");
}

tagged_test!(audiorec_records_a_capture_stream_and_never_publishes_a_failed_one, [Audio, AudioService, Service, Storage, Process, Filesystem], id = "kernel.applications.audiorec_records_a_capture_stream_and_never_publishes_a_failed_one", covers = ["audiorec", "bin.audiorec", "pcm", "storage", "wav"]);
fn audiorec_records_a_capture_stream_and_never_publishes_a_failed_one() {
	// The real `audiorec.lsexe`, the real AudioService, and a harness standing in for the
	// virtio-snd driver - so everything between the device and the file on the volume is the code
	// that runs on a machine with a microphone. What the harness supplies is the one thing a test
	// machine cannot: a period with KNOWN SAMPLES in it, which is what makes "the recording is the
	// audio that arrived" an assertion rather than a hope.
	//
	// The signal is constant IN TIME AND DIFFERENT PER CHANNEL, which is what makes it able to catch
	// something. Resampling a constant gives the constant back, so every sample in the finished file
	// is one known value - and because the two channels differ, a mono recording distinguishes their
	// AVERAGE from either of them. A downmix that quietly kept the left channel would pass against a
	// signal that is the same on both, which is exactly the test that measures nothing.
	use object::channel::{Channel, Message};
	use object::rights::Rights;
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	const LEFT: i16 = 12_000;
	const RIGHT: i16 = 4_000;
	const MONO: i16 = 8_000;
	// One device period: 512 stereo frames of signed-16-bit little-endian, which is what
	// driver.virtio-snd hands back for a capture command.
	const PERIOD_BYTES: usize = 2_048;

	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let audio_elf = program_elf(&package, volume, b"audio_service").expect("audio_service");
	let audiorec_elf = program_elf(&package, volume, b"audiorec").expect("audiorec tool");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);

	// AudioService, with this test as its driver.
	let (audio_boot_kernel, audio_boot_user) = Channel::create();
	let (service_server, _service_client) = Channel::create();
	let (snd_host, snd_service) = Channel::create();
	let (audio_admin, admin) = Channel::create();
	let _audio_service = spawn_dynamic_test_process(sched::root_domain(), audio_elf, audio_boot_user);
	send_cap(&audio_boot_kernel, b"ADMIN", admin, Rights::ALL).expect("the admin channel");
	send_cap(&audio_boot_kernel, b"SERVE", service_server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("the serve channel");
	// THE PROVIDER CATALOGUE, LAST. AudioService is not handed a device any more - it subscribes to
	// the audio kind and opens a connection to what it finds, so the harness answers that
	// conversation. See `serve_provider_catalogue`.
	let (catalogue_server, catalogue_client) = Channel::create();
	send_cap(&audio_boot_kernel, b"CATALOGUE", catalogue_client, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("the catalogue channel");
	// THE IDLE-LATENCY PRIVILEGE AND THE OBSERVATION ROOT, neither of which this harness gives - both tags still
	// arrive, carrying nothing, because the bootstrap is read positionally: missing, the service waited for them
	// and never reported in.
	audio_boot_kernel.send(Message::new(b"LATENCY".to_vec(), alloc::vec::Vec::new())).expect("the latency tag");
	audio_boot_kernel.send(Message::new(b"STATS".to_vec(), alloc::vec::Vec::new())).expect("the stats tag");
	audio_boot_kernel.send(Message::new(b"CONTROL".to_vec(), alloc::vec::Vec::new())).expect("the control tag");
	sched::run_until_idle();
	assert_eq!(&audio_boot_kernel.recv().expect("AudioService online report").bytes[..], b"AudioService: online");
	crate::tests::serve_provider_catalogue(&catalogue_server, device_proto::generated::liber::device::v1::ProviderKind::Audio, snd_service).expect("the catalogue answered the subscription and the connection");
	sched::run_until_idle();

	// THE CAPTURE GRANT, WHICH IS NOT THE PLAYBACK ONE. `open-captures` is op 2 on `audio-admin`;
	// what it mints may record and may not make a sound, which the next block checks.
	let capture_grant = |corr: u32| -> alloc::sync::Arc<Channel> {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&2u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		audio_admin.send(Message::new(request, alloc::vec::Vec::new())).expect("open-captures request");
		sched::run_until_idle();
		let reply = audio_admin.recv().expect("open-captures reply");
		assert_eq!(le_u32(&reply.bytes, 0), corr);
		assert_eq!(reply.bytes[4], 1, "the launcher may mint a capture connection");
		reply.caps.first().expect("the capture connection").object().into_any_arc().downcast::<Channel>().expect("the grant is a channel")
	};

	// A capture grant is not a playback grant. `beep` is op 1 and `open-stream` is op 2 on `audio`;
	// both are refused on a connection minted for recording.
	{
		let scoped = capture_grant(60);
		let mut denied_beep = alloc::vec::Vec::new();
		denied_beep.extend_from_slice(&1u16.to_le_bytes());
		denied_beep.extend_from_slice(&61u32.to_le_bytes());
		denied_beep.extend_from_slice(&440u16.to_le_bytes());
		denied_beep.extend_from_slice(&10u32.to_le_bytes());
		scoped.send(Message::new(denied_beep, alloc::vec::Vec::new())).expect("scoped beep request");
		let mut denied_stream = alloc::vec::Vec::new();
		denied_stream.extend_from_slice(&2u16.to_le_bytes());
		denied_stream.extend_from_slice(&62u32.to_le_bytes());
		denied_stream.extend_from_slice(&48_000u32.to_le_bytes());
		denied_stream.push(2);
		scoped.send(Message::new(denied_stream, alloc::vec::Vec::new())).expect("scoped open-stream request");
		sched::run_until_idle();
		assert_eq!(scoped.recv().expect("scoped beep denial").bytes[4], 0, "a recorder may not make a sound");
		assert_eq!(scoped.recv().expect("scoped open-stream denial").bytes[4], 0, "nor open a playback stream");
	}

	// Run `audiorec` to completion, answering every capture command the service sends the driver
	// with one period of `TONE`. Returns what the tool printed.
	let record = |arguments: &[u8], system: &mut StorageHarness| -> alloc::vec::Vec<u8> {
		let grant = capture_grant(70);
		let (bootstrap, child) = Channel::create();
		let (stdout, child_stdout) = Channel::create();
		let process = spawn_dynamic_test_process(sched::root_domain(), audiorec_elf, child);
		send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("the tool's stdout");
		bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
		bootstrap.send(Message::new(launch_context(arguments, b"vol://system"), alloc::vec::Vec::new())).expect("the tool's arguments");
		send_cap(&bootstrap, b"SYSTEM", system.client.clone(), Rights::ALL).expect("the tool's system volume");
		for tag in [b"MEDIA".as_slice(), b"ISO".as_slice(), b"UDF".as_slice(), b"USB".as_slice(), b"RAM".as_slice(), b"TMP".as_slice()] {
			bootstrap.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).expect("an absent volume");
		}
		bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("volume bundle terminator");
		send_cap(&bootstrap, b"AUDIO_CAPTURE", grant, Rights::ALL).expect("the tool's capture grant");

		let mut line = None;
		for _ in 0..200_000 {
			system.pump();
			// The driver's side of the protocol: a one-byte message is a command, `1` asks for a
			// period and `2` ends the stream, `3` asks for the playback counters - which this
			// stand-in keeps none of, so it refuses with an empty answer as `virtio-snd` does - and `4`
			// asks what the device is, which it refuses too: the fixed 48 kHz stereo every provider
			// spoke before it was asked. Anything else here would be a playback period, which this
			// test never produces.
			if let Ok(command) = snd_host.recv() {
				match command.bytes.as_slice() {
					[4] => snd_host.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("the format refused"),
					[1] => {
						let mut period = alloc::vec::Vec::with_capacity(PERIOD_BYTES);
						while period.len() < PERIOD_BYTES {
							period.extend_from_slice(&LEFT.to_le_bytes());
							period.extend_from_slice(&RIGHT.to_le_bytes());
						}
						snd_host.send(Message::new(period, alloc::vec::Vec::new())).expect("a captured period");
					}
					[2] => snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("the capture stop ACK"),
					[3] => snd_host.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("the counters refused"),
					other => panic!("the service sent the driver something that is not a capture command: {other:?}"),
				}
			}
			if line.is_none()
				&& let Ok(message) = stdout.recv()
			{
				line = Some(message.bytes);
			}
			if line.is_some() && process.is_terminated() {
				break;
			}
			sched::run_until_idle();
		}
		assert!(process.is_terminated(), "the recorder exits");
		line.expect("the recorder prints a result")
	};

	// A second of 8 kHz mono, which is the interesting shape: both a downmix and a downsample.
	let report = record(b"-r 8000 -c 1 -s 1 vol://system/TAKE.WAV", &mut system);
	// THE TWO NUMBERS THAT ARE NOT ROUND, ASSERTED RATHER THAN GLOSSED:
	//
	// `dropped=22` is the tail of the period that straddles the one-second mark. A device period is
	// 512 frames at 48 kHz, which is about 85 frames at 8 kHz, and 8000 is not a multiple of 85 - so
	// the last period carries 22 frames past the length that was asked for and they are not written.
	// It is a real two-and-three-quarter milliseconds of captured audio that did not reach the file,
	// which is why the tool says so instead of rounding it away.
	//
	// `peak=172` is the largest buffer the TOOL ever holds: one converted period, 86 mono frames of
	// two bytes. Not 2048, which is the device period AudioService converts - the recorder never
	// sees one. That is the whole claim behind "an hour of audio costs one period of memory".
	assert_eq!(&report[..], b"audiorec: 8000Hz/1ch/16-bit 8000fr duration=1000ms bytes=16044 dropped=22 peak=172\n", "unexpected report: {}", alloc::string::String::from_utf8_lossy(&report));

	let written = system.open(b"vol://system/TAKE.WAV", 0xaad20).expect("the recording is on the volume");
	let parsed = wav::Wav::parse(&written).expect("the recording is a WAV file this tree can read");
	assert_eq!(parsed.metadata().rate, 8_000);
	assert_eq!(parsed.metadata().channels, 1);
	assert_eq!(parsed.metadata().bits_per_sample, 16);
	assert_eq!(parsed.metadata().frames, 8_000, "the RIFF and data lengths were patched to what was recorded");
	let mut decoded = alloc::vec::Vec::new();
	let frames = parsed.decoder().read_i16_le(8_000, &mut decoded).expect("the recording decodes");
	assert_eq!(frames, 8_000);
	assert!(decoded.chunks_exact(2).all(|sample| i16::from_le_bytes([sample[0], sample[1]]) == MONO), "a mono recording of a stereo source is the average of the two channels");

	// AND THE OTHER SHAPE: 48 kHz stereo, where nothing is remixed and nothing is resampled, so the
	// interleaving is what is under test. A file whose channels were swapped, doubled or collapsed
	// decodes into something other than the pair that arrived.
	let stereo_report = record(b"-r 48000 -c 2 -s 1 vol://system/STEREO.WAV", &mut system);
	assert!(stereo_report.starts_with(b"audiorec: 48000Hz/2ch/16-bit 48000fr duration=1000ms bytes=192044 "), "unexpected report: {}", alloc::string::String::from_utf8_lossy(&stereo_report));
	let stereo_written = system.open(b"vol://system/STEREO.WAV", 0xaad22).expect("the stereo recording is on the volume");
	let stereo_parsed = wav::Wav::parse(&stereo_written).expect("the stereo recording parses");
	assert_eq!(stereo_parsed.metadata().channels, 2);
	assert_eq!(stereo_parsed.metadata().frames, 48_000);
	let mut stereo_decoded = alloc::vec::Vec::new();
	stereo_parsed.decoder().read_i16_le(48_000, &mut stereo_decoded).expect("the stereo recording decodes");
	assert!(stereo_decoded.chunks_exact(4).all(|frame| i16::from_le_bytes([frame[0], frame[1]]) == LEFT && i16::from_le_bytes([frame[2], frame[3]]) == RIGHT), "the stereo recording is not the pair of channels that arrived");

	// A DESTINATION THAT EXISTS IS NOT OVERWRITTEN, and the refusal happens before the microphone
	// is ever opened - so a mistyped path costs nothing and destroys nothing.
	let refused = record(b"-r 8000 -c 1 -s 1 vol://system/TAKE.WAV", &mut system);
	assert_eq!(&refused[..], b"audiorec: destination exists (use --force)\n");
	let again = system.open(b"vol://system/TAKE.WAV", 0xaad21).expect("the first recording is still there");
	assert_eq!(again, written, "a refused run changed the file it refused to write");
}

tagged_test!(audioconv_converts_across_volumes_and_never_writes_a_failed_conversion, [Audio, Service, Storage, Process, Filesystem], id = "kernel.applications.audioconv_converts_across_volumes_and_never_writes_a_failed_conversion", covers = ["adpcm", "aiff", "audioconv", "bin.audioconv", "flac", "pcm", "storage", "wav", "wavpack"]);
fn audioconv_converts_across_volumes_and_never_writes_a_failed_conversion() {
	// The real `audioconv.lsexe`, launched with a volume bundle and nothing else - no AudioService,
	// no device authority - converting between two StorageService volumes. What makes this worth
	// booting for is the last two cases: a conversion that cannot be written, and one that would
	// replace a destination it was not told it could. Neither may leave the destination changed.
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let audioconv_elf = program_elf(&package, volume, b"audioconv").expect("audioconv tool");

	// A quarter of a second of mono at 8 kHz, built here with the same encoder the tool uses, so
	// the fixture is a real WAV rather than bytes that happen to parse.
	let samples = governed_audio_fixture(2_000);
	let source_wav = {
		let format = pcm::Format::new(8_000, 1).expect("the fixture rate is one `Format` names");
		let mut encoder = wav::encode::Encoder::new(pcm::encode::VecSink::new(1 << 20), format, wav::encode::Output::Pcm { bits: 16 }).expect("the fixture encoder starts");
		encoder.push(&samples).expect("the fixture encodes");
		encoder.finish().expect("the fixture closes").0.into_bytes()
	};

	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	let media_image = fat16_image(&[(*b"SOURCE  WAV", source_wav.as_slice()), (*b"JUNK    BIN", b"not audio at all")], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);

	let help = run_volume_tool(audioconv_elf, b"--help", &mut system, &mut media);
	assert!(help.starts_with(b"usage: audioconv [options] <input> <output>\n"), "the help leads with its usage");
	for profile in [b"FLAC".as_slice(), b"AIFF".as_slice(), b"WAV-IMA".as_slice(), b"Ogg Vorbis".as_slice()] {
		assert!(help.windows(profile.len()).any(|window| window == profile), "the help omits a profile the table lists");
	}

	// Lossless, across volumes: media in, system out, and the samples must be the ones that went in.
	let line = run_volume_tool(audioconv_elf, b"vol://media/SOURCE.WAV vol://system/CROSS.FLAC", &mut system, &mut media);
	assert!(line.starts_with(b"audioconv: WAV 8000Hz/1ch/2000fr -> FLAC 8000Hz/1ch/2000fr duration=250ms bytes="), "unexpected report: {}", alloc::string::String::from_utf8_lossy(&line));
	assert!(line.ends_with(b" metadata=stripped\n"), "the report does not say what it dropped");
	let written = system.open(b"vol://system/CROSS.FLAC", 0xaad10).expect("the cross-volume FLAC opens");
	let decoded = decode_flac_samples(&written);
	assert_eq!(decoded, samples, "the lossless conversion did not survive the round trip");

	// And the other lossless container, resampled and remixed on the way, so the transforms are
	// exercised through the real tool rather than only in the library's own tests.
	let line = run_volume_tool(audioconv_elf, b"--rate 16000 --channels 2 vol://media/SOURCE.WAV vol://system/CROSS.AIFF", &mut system, &mut media);
	assert!(line.starts_with(b"audioconv: WAV 8000Hz/1ch/2000fr -> AIFF 16000Hz/2ch/4000fr duration=250ms bytes="), "unexpected report: {}", alloc::string::String::from_utf8_lossy(&line));
	let written = system.open(b"vol://system/CROSS.AIFF", 0xaad11).expect("the cross-volume AIFF opens");
	let converted = aiff::Aiff::parse(&written).expect("the AIFF parses");
	assert_eq!(converted.metadata().rate, 16_000);
	assert_eq!(converted.metadata().channels, 2);
	assert_eq!(converted.metadata().frames, 4_000);

	// The other lossless codec, and the one whose header carries no size that is only known at the
	// end - so it is the one this tool could stream to a pipe if it had one.
	let line = run_volume_tool(audioconv_elf, b"vol://media/SOURCE.WAV vol://system/CROSS.WV", &mut system, &mut media);
	assert!(line.starts_with(b"audioconv: WAV 8000Hz/1ch/2000fr -> WavPack 8000Hz/1ch/2000fr duration=250ms bytes="), "unexpected report: {}", alloc::string::String::from_utf8_lossy(&line));
	let written = system.open(b"vol://system/CROSS.WV", 0xaad16).expect("the cross-volume WavPack opens");
	assert_eq!(decode_wavpack_samples(&written), samples, "the WavPack conversion was not lossless");

	// Not audio at all, and a destination whose suffix names nothing.
	let junk = run_volume_tool(audioconv_elf, b"vol://media/JUNK.BIN vol://system/JUNK.FLAC", &mut system, &mut media);
	assert_eq!(junk, b"audioconv: unsupported audio format\n");
	let nameless = run_volume_tool(audioconv_elf, b"vol://media/SOURCE.WAV vol://system/OUT.BIN", &mut system, &mut media);
	assert_eq!(nameless, b"audioconv: unsupported audio format\n");

	// An existing destination is left alone unless `--force` says otherwise.
	let refused = run_volume_tool(audioconv_elf, b"vol://media/SOURCE.WAV vol://system/CROSS.FLAC", &mut system, &mut media);
	assert_eq!(refused, b"audioconv: destination exists (use --force)\n");
	assert_eq!(system.open(b"vol://system/CROSS.FLAC", 0xaad13).map(|bytes| decode_flac_samples(&bytes)), Some(samples.clone()), "a refused overwrite changed the destination");
	let forced = run_volume_tool(audioconv_elf, b"--force --compression 100 vol://media/SOURCE.WAV vol://system/CROSS.FLAC", &mut system, &mut media);
	assert!(forced.starts_with(b"audioconv: WAV 8000Hz/1ch/2000fr -> FLAC"), "--force did not convert");
	assert_eq!(system.open(b"vol://system/CROSS.FLAC", 0xaad14).map(|bytes| decode_flac_samples(&bytes)), Some(samples.clone()), "the forced overwrite is not the same audio");

	// A destination volume with no room. The conversion succeeds and the write does not, and what
	// was already there must survive byte for byte - the whole reason the tool converts before it
	// opens the destination.
	// WavPack, because a FAT name has three characters of suffix and `.flac` needs four - the one
	// place in this scenario where the medium decides which codec the case is written in.
	let previous = b"previous destination";
	let full_image = fat16_image(&[(*b"SOURCE  WAV", source_wav.as_slice()), (*b"KEEP    WV ", previous)], true);
	let mut full_media = StorageHarness::start(storage_elf, b"FATBLOCK", &full_image, full_image.len() as u64);
	let failure = run_volume_tool(audioconv_elf, b"--force vol://media/SOURCE.WAV vol://media/KEEP.WV", &mut system, &mut full_media);
	assert_eq!(failure, b"audioconv: cannot write output\n");
	assert_eq!(full_media.open(b"vol://media/KEEP.WV", 0xaad15), Some(previous.to_vec()), "a failed write did not preserve the previous destination");
}

// A deterministic quarter-second that a predictor can actually predict: a wandering tone rather
// than noise, so a lossless conversion of it is a test of the coder and not of a memcpy.
fn governed_audio_fixture(frames: usize) -> alloc::vec::Vec<i16> {
	let mut samples = alloc::vec::Vec::with_capacity(frames);
	let mut phase = 0i64;
	let mut velocity = 900i64;
	let mut state = 0x4f1b_a7c3u32;
	for _ in 0..frames {
		state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
		velocity -= phase / 48;
		velocity += ((state >> 20) as i64 & 0x1f) - 16;
		phase = (phase + velocity).clamp(-26_000, 26_000);
		samples.push(phase as i16);
	}
	samples
}

fn decode_wavpack_samples(bytes: &[u8]) -> alloc::vec::Vec<i16> {
	let file = wavpack::WavPack::parse(bytes).expect("the written WavPack parses");
	let mut decoder = file.decoder();
	let mut samples = alloc::vec::Vec::new();
	let mut chunk = alloc::vec::Vec::new();
	while decoder.read_i16_le(512, &mut chunk).expect("the written WavPack decodes") != 0 {
		for pair in chunk.chunks_exact(2) {
			samples.push(i16::from_le_bytes([pair[0], pair[1]]));
		}
	}
	samples
}

fn decode_flac_samples(bytes: &[u8]) -> alloc::vec::Vec<i16> {
	let file = flac::Flac::parse(bytes).expect("the written FLAC parses");
	let mut decoder = file.decoder();
	let mut samples = alloc::vec::Vec::new();
	let mut chunk = alloc::vec::Vec::new();
	while decoder.read_i16_le(512, &mut chunk).expect("the written FLAC decodes") != 0 {
		for pair in chunk.chunks_exact(2) {
			samples.push(i16::from_le_bytes([pair[0], pair[1]]));
		}
	}
	samples
}

// `Memory` IS A TAG OF THIS TEST, AND THE ASSERTIONS BELOW ARE WHY.
//
// It was taken off here on 2026-08-27 and put back the same day. The reasoning for removing it was
// that an application test which merely allocates is not a memory test - which is a sound rule and
// the wrong test to apply it to. This one asserts on the measured peak of three conversions, on the
// 4K peak fitting `IMGCONV_MEMORY_LIMIT`, and on a conversion under an 80 MB Domain failing with a
// typed diagnostic while leaving its destination byte-for-byte intact. That is memory governance,
// not memory traffic, and a change to the Domain accounting should reach it.
//
// WHAT WAS ACTUALLY WRONG WAS THE CALLER. This test costs 1149 SECONDS on an emulated aarch64, and
// `qemu-arch-profiles` reached it eight times by asking for the whole `memory` tag to assert five
// things about interrupt controllers. The tag was honest; the question was not. The gate now names
// the tags it needs, and this test is not among them.
tagged_test!(imgconv_governed_working_set_is_measured, [Image, Memory, Process, Service, Storage], id = "kernel.applications.imgconv_governed_working_set_is_measured", covers = ["bin.imgconv", "imgconv", "png", "webp"]);
fn imgconv_governed_working_set_is_measured() {
	use object::domain::{Domain, UNLIMITED};
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	// Mirrors `IMGCONV_MEMORY_LIMIT` in `permission_manager.rs`, which is where the production
	// value and the reasoning behind it live. A kernel test cannot read a userspace service's
	// constant, so this is a copy - and a copy that drifts asserts against a quota nobody
	// enforces, which is why the two carry each other's name.
	const IMGCONV_MEMORY_LIMIT: u64 = 128 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let imgconv_elf = program_elf(&package, volume, b"imgconv").expect("imgconv tool");
	let mut system = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	let source = pix::RgbaImage::new(2, 2, alloc::vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255]).expect("source image");
	let source_bmp = bmp::encode_rgba(&source).expect("encode source BMP");

	let media_image = fat16_image(&[(*b"SOURCE  BMP", source_bmp.as_slice())], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);
	let full_hd_domain = Domain::new_child(&sched::root_domain(), IMGCONV_MEMORY_LIMIT, UNLIMITED, UNLIMITED).expect("a live parent takes a child");
	let (full_hd, full_hd_peak) = run_volume_tool_in(full_hd_domain, imgconv_elf, b"--resize 1920x1080 --compression 100 vol://media/SOURCE.BMP vol://media/FHD.PNG", &mut system, &mut media);
	assert!(full_hd.starts_with(b"imgconv: BMP 2x2 -> PNG 1920x1080 compression=100 bytes="));
	let full_hd_output = media.open(b"vol://media/FHD.PNG", 0xf1080).expect("1080p output opens");
	let full_hd_image = png::decode_rgba(&full_hd_output).expect("1080p output decodes");
	assert_eq!((full_hd_image.width, full_hd_image.height), (1920, 1080));

	let media_image = fat16_image(&[(*b"SOURCE  BMP", source_bmp.as_slice())], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);
	let ultra_hd_domain = Domain::new_child(&sched::root_domain(), IMGCONV_MEMORY_LIMIT, UNLIMITED, UNLIMITED).expect("a live parent takes a child");
	let (ultra_hd, ultra_hd_peak) = run_volume_tool_in(ultra_hd_domain, imgconv_elf, b"--resize 3840x2160 --compression 100 vol://media/SOURCE.BMP vol://media/UHD.PNG", &mut system, &mut media);
	assert!(ultra_hd.starts_with(b"imgconv: BMP 2x2 -> PNG 3840x2160 compression=100 bytes="));
	let ultra_hd_output = media.open(b"vol://media/UHD.PNG", 0xf2160).expect("4K output opens");
	let ultra_hd_image = png::decode_rgba(&ultra_hd_output).expect("4K output decodes");
	assert_eq!((ultra_hd_image.width, ultra_hd_image.height), (3840, 2160));

	let animation = include_bytes!("../../user/libs/image/webp/tests/data/external-animation.webp");
	let media_image = fat16_image(&[(*b"ANIM    WEB", animation)], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);
	let animation_domain = Domain::new_child(&sched::root_domain(), IMGCONV_MEMORY_LIMIT, UNLIMITED, UNLIMITED).expect("a live parent takes a child");
	let (animation_line, animation_peak) = run_volume_tool_in(animation_domain, imgconv_elf, b"vol://media/ANIM.WEB vol://media/ANIM.GIF", &mut system, &mut media);
	assert!(animation_line.starts_with(b"imgconv: WebP 23x15 -> GIF 23x15 quality=100 bytes="));
	let animation_output = media.open(b"vol://media/ANIM.GIF", 0xa11).expect("animation output opens");
	let converted_animation = gif::decode(&animation_output).expect("animation output decodes");
	assert_eq!((converted_animation.width, converted_animation.height, converted_animation.frames.len()), (23, 15, 2));
	assert!(full_hd_peak > 1920 * 1080 * 4, "1080p peak includes more than the final RGBA buffer");
	assert!(ultra_hd_peak > 3840 * 2160 * 4, "4K peak includes more than the final RGBA buffer");
	assert!(ultra_hd_peak > full_hd_peak, "4K conversion has a larger whole-process peak");
	assert!(ultra_hd_peak < IMGCONV_MEMORY_LIMIT, "measured 4K conversion fits the production quota");

	let previous = b"preserved after quota failure";
	let media_image = fat16_image(&[(*b"SOURCE  BMP", source_bmp.as_slice()), (*b"KEEP    PNG", previous)], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);
	let limited_domain = Domain::new_child(&sched::root_domain(), 80 * 1024 * 1024, UNLIMITED, UNLIMITED).expect("a live parent takes a child");
	let (failure, limited_peak) = run_volume_tool_result(limited_domain, imgconv_elf, b"--force --resize 3840x2160 --compression 100 vol://media/SOURCE.BMP vol://media/KEEP.PNG", &mut system, &mut media);
	assert_eq!(failure, Some(b"imgconv: out of memory\n".to_vec()), "quota failure reports a typed diagnostic");
	assert_eq!(media.open(b"vol://media/KEEP.PNG", 0xfa17), Some(previous.to_vec()), "quota failure preserves the previous destination byte-for-byte");
	assert!(limited_peak <= 80 * 1024 * 1024, "quota failure never exceeds its Domain limit");

	// The shipped corpus, which is what the production quota actually has to hold and what the
	// original measurement left out. Every case above upscales from a 2x2 BMP or a 23x15 WebP,
	// so the decoded INPUT costs nothing and the peak is essentially one output buffer. The
	// system volume ships one image - `wallpapers/logo.webp`, a 3840x2160 lossy WebP - and
	// converting it needs the decoded input AND the output at once, which is the term a
	// synthetic upscale can never show. `imgconv` could not convert it inside 96 MiB.
	// Measured in a deliberately generous Domain rather than in the production one, so that
	// this reports how much the conversion NEEDS instead of only that the quota refused it.
	// An `out of memory` line is the least useful possible answer to "what should the quota
	// be" - it is what the original 96 MiB produced here, and it says nothing about by how
	// much. The production statement is then a comparison against a number in hand.
	const MEASUREMENT_CEILING: u64 = 512 * 1024 * 1024;
	// 15 MB of media against a 2.2 MB output, so capacity cannot be what decides this. The
	// default 2.5 MB is close enough to the output size to be a suspect, and FAT16 caps at
	// 65,524 clusters - asking for 65,536 produces an image the driver will not accept, which
	// looks like the same `cannot write output` and is not.
	let media_image = fat16_image_with_clusters(&[], false, 30_000);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &media_image, media_image.len() as u64);
	let corpus_domain = Domain::new_child(&sched::root_domain(), MEASUREMENT_CEILING, UNLIMITED, UNLIMITED).expect("a live parent takes a child");
	let (wallpaper, wallpaper_peak) = run_volume_tool_in(corpus_domain, imgconv_elf, b"vol://system/wallpapers/logo.webp vol://media/LOGO.PNG", &mut system, &mut media);
	assert!(wallpaper.starts_with(b"imgconv: WebP 3840x2160 -> PNG 3840x2160"), "the shipped wallpaper converts, got {:?}", core::str::from_utf8(&wallpaper));
	assert!(wallpaper_peak > ultra_hd_peak, "a 4K input costs more than a 4K output alone - decoded input and output are live together");
	assert!(wallpaper_peak < IMGCONV_MEMORY_LIMIT, "the shipped corpus must fit the production quota: measured {} bytes against a {} byte limit", wallpaper_peak, IMGCONV_MEMORY_LIMIT);

	serial_println!("imgconv governed memory: 1920x1080={} bytes, 3840x2160={} bytes, animation={} bytes, shipped 4K wallpaper={} bytes", full_hd_peak, ultra_hd_peak, animation_peak, wallpaper_peak);
}

tagged_test!(wasi_host_runs_a_component, [Component, Service], id = "kernel.applications.wasi_host_runs_a_component", covers = ["bin.wasi_host", "wasm"]);
fn wasi_host_runs_a_component() {
	// The wasi_host (a ring-3 process) loads an embedded Wasm component and runs it
	// on the `wasm` runtime. The component's only import, `liber.read`, is wired by
	// the host to read the one granted file (vol://system/hello.txt) through
	// StorageService into the component's linear memory - a WASI-style world: the
	// component has no other capability and can reach nothing it was not given. The
	// bytes the component read must equal the file straight from the volume, proving
	// a Wasm component performed a capability-gated operation via a host import
	// mapped to a native service.
	let (expected, status, actual) = run_wasi_scenario().expect("the wasi scenario should run");
	assert!(!expected.is_empty(), "the granted file should not be empty");
	assert_eq!(actual, expected, "the component read the granted file's bytes through the host import");
	// AND THE STATUS SAYS SO, which is the half the report used to drop. `count.max(0)` turned a
	// refusal into zero bytes, and a successful read of an empty file is also zero bytes - so the
	// supervisor could not tell "you may not" from "there was nothing there". The status is the
	// byte count on success and a negative status on refusal, and the two are now different
	// messages rather than the same empty one.
	assert_eq!(status, expected.len() as i32, "the report's status is the count the component read, not a sign the payload has to be guessed from");
}

tagged_test!(the_hosts_report_tells_an_empty_file_from_a_refusal, [Component, Service], id = "kernel.applications.the_hosts_report_tells_an_empty_file_from_a_refusal", covers = ["bin.wasi_host", "wasm"]);
fn the_hosts_report_tells_an_empty_file_from_a_refusal() {
	// THE TWO SHAPES `wasi_host_runs_a_component` CANNOT REACH, and the two the status word exists
	// for. That test runs against the real system volume, where the granted file exists and is not
	// empty - one of three answers the protocol can give, and the only one covered. The other two
	// produce an IDENTICAL payload (none) and are distinguished only by the status: a refusal is
	// negative, and a successful read of an empty file is zero.
	//
	// Before the status existed the host sent `count.max(0)` bytes and nothing else, so a
	// supervisor received an empty message either way and could not tell "you may not" from "there
	// was nothing there". Four rounds of work went into separating those two answers and the last
	// hop undid it; these are the two cases that say it stays undone.
	//
	// The volumes are built here rather than staged, through the archive writer `abi` already
	// carries - so this needs no build change and cannot drift from what the system volume happens
	// to contain.

	// An empty granted file: status ZERO, empty payload, and NOT an error.
	let empty = run_wasi_scenario_over(&[(b"hello.txt", b"")]).expect("the scenario runs against an empty granted file");
	assert_eq!(empty.status, 0, "an empty file read successfully is a count of zero, not a refusal");
	assert!(empty.payload.is_empty(), "and there is nothing after the status");

	// The granted file ABSENT: the volume answers and says no, which reaches the guest as a
	// negative status and reaches the supervisor as the same negative status.
	let missing = run_wasi_scenario_over(&[(b"other.txt", b"something else")]).expect("the scenario runs against a volume without the granted file");
	assert!(missing.status < 0, "a granted file that is not there is a refusal, not a zero-byte read (status {})", missing.status);
	assert!(missing.payload.is_empty(), "and a refusal carries no payload");

	// AND THE TWO ARE DIFFERENT ANSWERS, which is the entire point and the thing the old report
	// could not express.
	assert_ne!(empty.status, missing.status, "an empty file and a refusal must not arrive as the same report");
}

tagged_test!(powerbox_grants_a_picked_file_to_a_component, [Component, Service], id = "kernel.applications.powerbox_grants_a_picked_file_to_a_component", covers = ["kernel", "services"]);
fn powerbox_grants_a_picked_file_to_a_component() {
	// A Wasm component with NO filesystem access of its own runs under wasi_host,
	// which holds only a FilePicker client. The component's read import goes through
	// the picker, which (standing in for the user's choice) opens the chosen file
	// over StorageService and hands back exactly that file as a handle<file>
	// capability; the host reads it into the component's memory. The bytes must equal
	// the picked file straight from the volume - the component gained access to
	// exactly one user-picked file, and to nothing else (the powerbox pattern).
	let (expected, actual) = run_powerbox_scenario().expect("the powerbox scenario should run");
	assert!(!expected.is_empty(), "the picked file should not be empty");
	assert_eq!(actual, expected, "the component read the user-picked file through the picker");
}

// THE CAPABILITIES EVERY PROBE BELOW IS DENIED past the font catalogue's: the service destinations added
// since, in `VOCABULARY` order. The summaries pin the WHOLE vocabulary - a capability that stops being
// enumerated stops being denied out loud - so each new one is added here, once, rather than to every string.
macro_rules! later_denials {
	() => {
		" bluetooth=deny bluetooth-operator=deny power-state=deny power-control=deny fixture-control=deny smartcard=deny camera=deny camera-capture=deny midi=deny midi-input=deny midi-output=deny modem-state=deny modem-data=deny modem-identity=deny modem-manage=deny spool=deny media-import=deny admin-request=deny admin-audit=deny admin-test=deny input-gamepad=deny tpm=deny tpm-measure=deny tpm-seal=deny bmc=deny typec=deny typec-control=deny system-sleep=deny sleep-wake=deny processor-power=deny brightness=deny brightness-control=deny bluetooth-gatt=deny audio-control=deny audio-voice=deny bluetooth-serial=deny host-share=deny restart-policy=deny"
	};
}

tagged_test!(permission_manager_enforces_static_and_dynamic_probe_policy, [Service, Process, PermissionService], id = "kernel.applications.permission_manager_enforces_static_and_dynamic_probe_policy", covers = ["bin.permission_manager", "kernel", "services"]);
fn permission_manager_enforces_static_and_dynamic_probe_policy() {
	declare_permission_cohort("kernel.applications.permission_manager_enforces_static_and_dynamic_probe_policy", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the permission probe scenario should run");
	assert!(!result.expected.is_empty(), "the granted file should not be empty");
	assert_eq!(result.probe_read, result.expected, "the sandboxed component read its one granted file through the storage grant");
	// AND THE VOCABULARY IS THE WHOLE VOCABULARY, which is what these summaries pin (2026-09-02).
	//
	// IT GREW AGAIN AND THE SUMMARIES WERE STALE (2026-09-13). The font catalogue added
	// `font-catalogue` and `font-admin`, and these four summaries still ended at `app-assets` - so the
	// suite failed on the very property it exists to hold: a capability that stops being enumerated
	// stops being denied out loud. The two are denied to every probe whose manifest asks for neither,
	// which is what the strings below now say.
	//
	// `device-policy` and `session` were missing from `VOCABULARY` - the array PermissionManager
	// WALKS to deliver a launch's grants - so no manifest row could deliver either, however plainly
	// it granted them: `lsdev` received the configuration client under the policy tag and reported no
	// operator authority, and `kill` had no session client at all. Both are in the array now, and
	// both appear in every summary below as `deny` for probes whose manifests ask for neither -
	// which is exactly what these assertions are for. A capability that stops being enumerated stops
	// being denied out loud, and the summary is the only place that shows it.
	assert_eq!(result.probe_summary.as_slice(), concat!("storage=grant log=grant network=deny device=deny device-policy=deny config=deny time=deny audio=deny input=deny graph=deny resource=deny process=deny permission=deny supervisor=deny session=deny volumes=deny services=deny usb=deny display=deny input-keys=deny audio-stream=deny audio-capture=deny app-assets=deny font-catalogue=deny font-admin=deny", later_denials!()).as_bytes(), "sandbox_probe was granted exactly its manifest - storage and log - and denied every other capability in the vocabulary");
	assert_eq!(result.request_read.as_slice(), b"storage denied", "request_probe's undeclared storage request was refused by the headless policy default");
	assert_eq!(result.request_summary.as_slice(), concat!("storage=deny log=grant network=deny device=deny device-policy=deny config=deny time=deny audio=deny input=deny graph=deny resource=deny process=deny permission=deny supervisor=deny session=deny volumes=deny services=deny usb=deny display=deny input-keys=deny audio-stream=deny audio-capture=deny app-assets=deny font-catalogue=deny font-admin=deny", later_denials!(), " storage=deny(dynamic)").as_bytes(), "request_probe's static grants and dynamic denial were recorded independently");
}

tagged_test!(permission_manager_runs_tools_with_minimal_grants, [Service, Process, PermissionService], id = "kernel.applications.permission_manager_runs_tools_with_minimal_grants", covers = ["bin.permission_manager", "kernel", "services"]);
fn permission_manager_runs_tools_with_minimal_grants() {
	declare_permission_cohort("kernel.applications.permission_manager_runs_tools_with_minimal_grants", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	assert_eq!(result.date_read.len(), 21, "date rendered a 20-byte ISO-8601 UTC instant and newline");
	assert_eq!(result.date_read[4], b'-', "date separates the year and month");
	assert_eq!(result.date_read[7], b'-', "date separates the month and day");
	assert_eq!(result.date_read[10], b'T', "date separates the date and time");
	assert_eq!(result.date_read[13], b':', "date separates the hour and minute");
	assert_eq!(result.date_read[16], b':', "date separates the minute and second");
	assert_eq!(result.date_read[19], b'Z', "date reports UTC");
	assert_eq!(result.date_read[20], b'\n', "date ended its stdout line");
	assert_eq!(result.date_summary.as_slice(), concat!("storage=deny log=deny network=deny device=deny device-policy=deny config=deny time=grant audio=deny input=deny graph=deny resource=deny process=deny permission=deny supervisor=deny session=deny volumes=deny services=deny usb=deny display=deny input-keys=deny audio-stream=deny audio-capture=deny app-assets=deny font-catalogue=deny font-admin=deny", later_denials!()).as_bytes(), "date received only its time grant");
	assert_eq!(result.cat_read, result.expected, "cat printed its file through the storage grant");
	// THE SHAPE AND THE FACTS, NOT ONE FROZEN LINE. `ip` now renders a section per table - addresses,
	// routes, routers, resolvers, neighbours - and how many rows each has depends on what the link
	// offered this boot. What must be true every time is that it spoke to the service at all and that
	// the interface it described is this one.
	let rendered: &[u8] = result.ip_read.as_slice();
	let contains = |needle: &[u8]| rendered.windows(needle.len()).any(|window| window == needle);
	// THE FAILURE CARRIES WHAT IT JUDGED. A tool's output assertion that says only "did not match"
	// leaves the next reader to boot the system again before they can see what it printed.
	let shown: &str = core::str::from_utf8(rendered).unwrap_or("<not utf-8>");
	assert!(rendered.starts_with(b"net0 (if"), "ip named the interface and its generation, and printed: {shown}");
	assert!(contains(b"mac 52:54:00:12:34:56"), "ip rendered the hardware address from its typed NetworkService grant, and printed: {shown}");
	assert!(contains(b"mtu 1500"), "ip rendered the interface MTU");
	assert!(contains(b"address 10.0.2.15/24 preferred"), "ip rendered the IPv4 address with its prefix and state");
	assert!(contains(b"route 0.0.0.0/0 via 10.0.2.2"), "ip rendered the default route and the router it goes through");
	assert_eq!(result.ip_summary.as_slice(), concat!("storage=deny log=deny network=grant device=deny device-policy=deny config=deny time=deny audio=deny input=deny graph=deny resource=deny process=deny permission=deny supervisor=deny session=deny volumes=deny services=deny usb=deny display=deny input-keys=deny audio-stream=deny audio-capture=deny app-assets=deny font-catalogue=deny font-admin=deny", later_denials!()).as_bytes(), "ip received only its network grant");
}

tagged_test!(permission_manager_mints_scoped_application_grants, [Service, Process, PermissionService], id = "kernel.applications.permission_manager_mints_scoped_application_grants", covers = ["bin.permission_manager", "kernel", "services"]);
fn permission_manager_mints_scoped_application_grants() {
	declare_permission_cohort("kernel.applications.permission_manager_mints_scoped_application_grants", PermissionCohort::Scoped);
	let result = permission_scenario_result(PermissionCohort::Scoped).expect("the scoped application grant scenario should run");
	assert_eq!(result.graphics_read.as_slice(), b"graphics grants\n", "the graphics probe received process-bound display, key-only input and playback-only audio grants");
	assert!(result.graphics_start_ns != 0, "the governed app cold-start path is measured");
}

// THE SPOOL AND IMPORT AUTHORITIES, GRANTED BY THE PRODUCTION MANAGER AND BY NOTHING ELSE. `spool_probe`'s row
// grants `spool`, `import_probe`'s `media-import`, and `date`'s neither. The manager resolves each service's root
// by name the first time it needs it and mints a fresh connection from it for every launch - each launch its own
// client context, which is what both services charge and scope by - and a component whose row does not name an
// authority receives nothing under its tag.
tagged_test!(permission_manager_grants_spool_and_import_to_their_probes_alone, [Service, Process, PermissionService], id = "kernel.applications.permission_manager_grants_spool_and_import_to_their_probes_alone", covers = ["bin.permission_manager", "kernel", "services"]);
fn permission_manager_grants_spool_and_import_to_their_probes_alone() {
	let report = crate::tests::run_permission_resolved_grant_scenario().expect("the resolved grant scenario should run");
	let [spool_first, spool_second, import_first, import_second, date] = &report.launches[..] else { panic!("five launches were driven, {} observed", report.launches.len()) };
	for (label, launch) in [
		("the first spool_probe", spool_first),
		("the second spool_probe", spool_second),
		("the first import_probe", import_first),
		("the second import_probe", import_second),
		("date", date),
	] {
		assert!(launch.reply.len() >= 5 && launch.reply[4] == 1, "{label} was launched, got {:?}", launch.reply);
	}
	let carried = |launch: &crate::tests::GrantedLaunch, tag: &[u8]| launch.messages.iter().filter(|(bytes, _)| bytes.as_slice() == tag).map(|(_, capability)| *capability).collect::<alloc::vec::Vec<bool>>();
	let reached = |launch: &crate::tests::GrantedLaunch| launch.reaches.iter().map(|(tag, at)| (tag.clone(), *at)).collect::<alloc::vec::Vec<_>>();
	assert_eq!(report.resolves, [b"SPOOL".to_vec(), b"IMPORT".to_vec()], "each root was resolved by name, once, and nothing else was asked of the broker");
	assert_eq!(report.minted, [b"SPOOL".to_vec(), b"SPOOL".to_vec(), b"IMPORT".to_vec(), b"IMPORT".to_vec()], "a connection was minted on the right root for each granted launch");
	assert_eq!(carried(spool_first, b"SPOOL"), [true], "the first spool_probe received one spool capability");
	assert_eq!(reached(spool_first), [(b"SPOOL".to_vec(), Some(0))]);
	assert_eq!(reached(spool_second), [(b"SPOOL".to_vec(), Some(1))], "the second its own, never a copy of the first");
	assert_eq!(carried(import_first, b"IMPORT"), [true], "the first import_probe received one import capability");
	assert_eq!(reached(import_first), [(b"IMPORT".to_vec(), Some(2))]);
	assert_eq!(reached(import_second), [(b"IMPORT".to_vec(), Some(3))], "the second its own");
	assert!(carried(import_first, b"SPOOL").is_empty() && carried(spool_first, b"IMPORT").is_empty(), "neither probe received the other's authority");
	assert!(carried(date, b"SPOOL").is_empty() && carried(date, b"IMPORT").is_empty(), "date, whose row names neither, received neither");
	assert!(date.messages.iter().any(|(bytes, capability)| bytes.as_slice() == b"TIME" && *capability), "and received the grant its row does name");
}

tagged_test!(component_host_runs_an_sdk_component, [Component, Service, Slow], id = "kernel.applications.component_host_runs_an_sdk_component", covers = ["bin.component_host", "liber_component", "wasm"]);
fn component_host_runs_an_sdk_component() {
	// component_host (a ring-3 process) loads a real Wasm component - built by the Rust
	// SDK and served from storage as vol://system/components/liber_component/app.wasm, not embedded in the kernel
	// image - and runs it. Its three imports are resolved by name and wired to two
	// typed services with no ambient authority: `read` / `write` to StorageService,
	// `log` to LogService. The component reads its one granted file, upper-cases it,
	// logs the result through LogService, writes it back, and returns the count; the
	// host also calls the component's float `score` export. The bytes the component
	// produced must equal the upper-cased granted file (a real SDK component performed a
	// capability-gated filesystem read and transformed it on the interpreter), the log
	// grant must have been reached (the second typed service was wired - no ambient
	// authority), and score(10) must be 17 (the float path on genuine toolchain output).
	let run = run_component_scenario().expect("the component scenario should run");
	assert!(!run.expected.is_empty(), "the granted file should not be empty");
	assert_eq!(run.report.output, run.expected, "the component read, transformed, and returned its granted file's bytes through the host imports");

	// AND THE WRITE IS REFUSED HERE, which is what this scenario's volume can honestly say.
	//
	// This test asserted that the component's bytes had been WRITTEN, and it could not have failed:
	// it compared the copy the host took on the way INTO the write import, which never goes near a
	// filesystem. Reading the file back afterwards - the only thing that proves a write - showed
	// the truth immediately: this scenario hands StorageService a `RAMDISK`, which mounts as
	// `ArchiveFs` over a mapped PKGARCH1 image, and an archive is read-only. Nothing was ever
	// written, in any run, since the test was written.
	//
	// So this is the READ-ONLY GRANT case, and it is worth having as one: the volume refuses,
	// `write_file` answers `None`, the host maps that to `STATUS_DENIED`, the guest reports it, and
	// the count comes back through the export's return value. That is the whole error model end to
	// end, on the path where "the write was empty" and "you are not allowed to write" used to be
	// the same answer.
	//
	// The POSITIVE case is `kernel.volume_layout.fresh_seeded_system_volume_...`, which runs the
	// same component against a real seeded LiberFS volume and reads `out.txt` back off it.
	assert!(run.report.readback.is_empty(), "a read-only grant persists nothing, so there is nothing to read back");
	assert_eq!(run.report.count, -1, "the component reported STATUS_DENIED: its write was refused rather than silently lost");
	assert!(run.report.logged, "the component reached its LogService grant - the second typed service was wired with no ambient authority");
	assert_eq!(run.report.score, 17, "the component's float `score` export computed trunc(10 * 1.5 + 2.0) on real toolchain output");
	// The case where truncation and flooring disagree: -3 * 1.5 + 2.0 is -2.5, which truncates to -2
	// and floors to -3. `score(10)` is 17 either way, so it could never have told them apart - and
	// the export's comment said `floor` while the cast truncated, which is how that stayed unnoticed.
	assert_eq!(run.report.score_negative, -2, "the float-to-int conversion rounds toward zero, as the cast does");
}

tagged_test!(a_redirection_is_a_governed_pipeline_stage_and_the_consumer_holds_no_storage, [Service, Process, PermissionService], id = "kernel.applications.a_redirection_is_a_governed_pipeline_stage_and_the_consumer_holds_no_storage", covers = ["bin.permission_manager", "kernel", "services"]);
fn a_redirection_is_a_governed_pipeline_stage_and_the_consumer_holds_no_storage() {
	// `cat < hello.txt` expands to `redirect_in hello.txt | cat` before anything is launched, and
	// this drives the expansion's product: `redirect_in hello.txt | readln`.
	//
	// WHAT IT PROVES IS THE DESIGN RATHER THAN THE FEATURE. `redirect_in` was authorized against its
	// own manifest, opened the file with the `volumes` grant that manifest gives it, and pushed the
	// bytes down an edge the broker allocated. The consumer holds no storage capability of any kind
	// - `readln`'s manifest grants nothing at all - so bytes reaching it can only have come through
	// the pipe. A redirection implemented inside the shell would have had to hand the child a file
	// capability or pump it from a process that has one; this is the reason it is not.
	declare_permission_cohort("kernel.applications.a_redirection_is_a_governed_pipeline_stage_and_the_consumer_holds_no_storage", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	assert!(!result.redirect_read.is_empty(), "the redirected pipeline produced output at all");
	// `readln` prefixes each line it reads with `in> `, which is what tells the file's bytes
	// arriving through the pipe from bytes reaching the terminal some other way. Asserted as "the
	// prefix immediately precedes content" rather than as an exact buffer, for the reason the
	// pipeline test beside this one gives: a producer is entitled to split its writes.
	assert!(result.redirect_read.windows(4).any(|window| window == b"in> "), "readln read what redirect_in sent and echoed it behind its own prefix, got {:?}", core::str::from_utf8(&result.redirect_read));
	// And what came through is the FILE, not a diagnostic: `hello.txt` is the volume's seeded
	// greeting, which the storage tests read through the service, so its own text is what to look
	// for rather than anything this test could have produced.
	assert!(result.redirect_read.windows(8).any(|window| window == b"Hello fr"), "the bytes are the file's, so a redirect_in that failed to open it cannot pass this: {:?}", core::str::from_utf8(&result.redirect_read));
	// The actual OPP file-creation payload is 48 copies of this 24-byte phrase, plus echo's
	// newline. It crosses the same broker before the real FAT media writer publishes it.
	let mut expected = b"independent-opp-payload-".repeat(48);
	expected.push(b'\n');
	assert!(result.stream_reads[3].is_empty(), "redirect_out completed without a diagnostic: {:?}", result.stream_reads[3]);
	assert_eq!(result.stream_reads[4], expected, "the oversized valid pipeline stored and read back every byte");
	assert_eq!(result.stream_reads[5], b"permission-manager-still-serving\n", "the same broker and ProcessService still launch tools after the large request");
}

// `2>&1` IS THE SAME PIPELINE WITH ONE FLAG, AND THE DIAGNOSTIC CHANGES SIDES.
//
// `a_failing_stage_reports_to_the_terminal_and_not_into_the_pipe` proves `cat ::not-a-path | readln`
// keeps the error off the stream. This is that request byte for byte with `merge-errors` set on the
// producer, and the assertion is the opposite one: the sentence now arrives at the consumer, behind
// `readln`'s `in> ` prefix. A pair, because either half alone would pass with the routing stuck.
//
// THE FLAG EXISTS BECAUSE THE SHELL CANNOT NAME THE ANSWER. `2>&1` asks for "wherever my output
// goes", and for a non-final stage that is an edge the broker allocates inside this transaction.
// The shell has no handle to it and never will - so unlike `<` and `>`, which become programs
// holding their own grant, this one has to be a request the broker interprets.
tagged_test!(a_migrated_stream_tool_reads_a_pipeline_the_way_it_reads_a_path, [Service, Process, PermissionService], id = "kernel.applications.a_migrated_stream_tool_reads_a_pipeline_the_way_it_reads_a_path", covers = ["bin.permission_manager", "kernel", "services"]);
fn a_migrated_stream_tool_reads_a_pipeline_the_way_it_reads_a_path() {
	// `redirect_in motd.txt | wc`, where `wc` was given NO PATH AND NO VOLUME ARGUMENT.
	//
	// Before the migration that line was a usage error: every one of these tools refused when it
	// got no path, because a path was the only input it had. What makes this pass is `Source`
	// answering "stdin" when there is a stdin - and the only thing that tells it so is the presence
	// of the endpoint, which is a capability the launch either carried or did not.
	declare_permission_cohort("kernel.applications.a_migrated_stream_tool_reads_a_pipeline_the_way_it_reads_a_path", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let counted: &[u8] = &result.stream_reads[2];
	assert!(!counted.is_empty(), "the counting pipeline produced output at all");
	// `motd.txt` is two lines, and `wc` prints the line count first. A `wc` that read nothing
	// prints a leading zero and one that lost a window prints a one, so the digit is the assertion.
	assert!(counted.starts_with(b"2 "), "wc counted the whole stream: {:?}", core::str::from_utf8(counted));
}

tagged_test!(a_consumer_that_stops_early_ends_the_pipeline_instead_of_hanging_it, [Service, Process, PermissionService], id = "kernel.applications.a_consumer_that_stops_early_ends_the_pipeline_instead_of_hanging_it", covers = ["bin.permission_manager", "kernel", "services"]);
fn a_consumer_that_stops_early_ends_the_pipeline_instead_of_hanging_it() {
	// `redirect_in motd.txt | head -n 1` - the broken-pipe case, and the thing it really pins is
	// that the run ENDS. `head` takes its line and drops its source, which closes the read end;
	// the producer discovers it at its next write and stops. Nothing in `head` asks for that - it
	// falls out of owning the endpoint - and if it did not work the producer would sit blocked on
	// a consumer that is gone and this scenario would never return.
	declare_permission_cohort("kernel.applications.a_consumer_that_stops_early_ends_the_pipeline_instead_of_hanging_it", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let taken: &[u8] = &result.stream_reads[1];
	assert!(taken.windows(5).any(|window| window == b"MOTD:"), "head printed the first line: {:?}", core::str::from_utf8(taken));
	// AND NOT THE SECOND. A `head` that ignored its count would print the whole file, which on a
	// two-line input is the difference between a limit that works and one that is never reached.
	assert!(!taken.windows(5).any(|window| window == b"Files"), "head stopped at one line: {:?}", core::str::from_utf8(taken));
}

tagged_test!(a_fan_out_stage_with_an_unwritable_destination_still_carries_the_stream, [Service, Process, PermissionService], id = "kernel.applications.a_fan_out_stage_with_an_unwritable_destination_still_carries_the_stream", covers = ["bin.permission_manager", "kernel", "services"]);
fn a_fan_out_stage_with_an_unwritable_destination_still_carries_the_stream() {
	// `redirect_in motd.txt | tee teed.txt | wc` on a volume that is a READ-ONLY ARCHIVE.
	//
	// So the destination cannot be opened, which is exactly the case `tee` documents a decision
	// for: a destination that fails is named on stderr and abandoned, and the stream the rest of
	// the line is built on carries on. The alternative - a failed destination ending the pipeline -
	// would mean `cmd | tee log | grep x` silently became a different command whenever the log
	// could not be written.
	//
	// Three stages, so it is also the multi-stage transaction: two edges allocated in one request,
	// and the middle stage both reading and writing.
	declare_permission_cohort("kernel.applications.a_fan_out_stage_with_an_unwritable_destination_still_carries_the_stream", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let counted: &[u8] = &result.stream_reads[0];
	// The destination really was refused - otherwise this test would be measuring the ordinary
	// three-stage case and calling it the failure case. The diagnostic shares the channel because
	// a stage's stderr is a duplicate of the caller's terminal, which is this test's channel.
	assert!(counted.windows(23).any(|window| window == b"cannot open for writing"), "tee's destination was refused: {:?}", core::str::from_utf8(counted));
	// AND THE STREAM STILL ARRIVED. `motd.txt` is two lines of 83 bytes, so this is the whole file
	// through three stages with the middle one's destination unusable.
	assert!(counted.windows(10).any(|window| window == b"2 13 83 83"), "the bytes reached the far end anyway: {:?}", core::str::from_utf8(counted));
}

tagged_test!(a_typed_line_goes_through_the_real_shell_and_comes_back_as_a_pipeline, [Service, Process, PermissionService, Shell], id = "kernel.applications.a_typed_line_goes_through_the_real_shell_and_comes_back_as_a_pipeline", covers = ["bin.permission_manager", "kernel", "services", "bin.shell"]);
fn a_typed_line_goes_through_the_real_shell_and_comes_back_as_a_pipeline() {
	// THE LAYER EVERY OTHER TEST HERE SKIPS. The pipeline tests beside this one are hand-written
	// requests to PermissionManager, which is the transaction and not the shell: the parse, the
	// redirection expansion, the launch and the status report are the half above it - and that is
	// where this milestone's defects were. A refused line ran as an ordinary command; a redirection
	// target that expanded to nothing became a stage with no argument; a foreground pipeline was
	// relayed rather than made a job. None of those are reachable from a broker request.
	//
	// So this spawns the real `shell` binary against the services already running in the scenario,
	// types `redirect_in motd.txt | wc` at its console as one line, and reads what comes back.
	// `motd.txt` is two lines of 83 bytes, so a leading count of 2 is the whole chain working:
	// lexed, expanded into stages, launched as one transaction through the broker, the bytes
	// carried down an edge, and the last stage's output printed on the terminal the shell was
	// given.
	declare_permission_cohort("kernel.applications.a_typed_line_goes_through_the_real_shell_and_comes_back_as_a_pipeline", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let out: &[u8] = &result.shell_read;
	let says = |needle: &[u8]| out.windows(needle.len()).any(|window| window == needle);
	assert!(!out.is_empty(), "the shell answered a typed line at all");
	assert!(!out.starts_with(b"<the shell"), "the shell started: {:?}", core::str::from_utf8(out));
	// `redirect_in motd.txt | wc`: two lines of 83 bytes, so this one string is the whole chain -
	// lexed, expanded into stages, launched as one transaction, carried down an edge, printed on
	// the terminal the shell was given.
	assert!(says(b"2 13 83 83"), "a two-stage pipeline ran: {:?}", core::str::from_utf8(out));
	// `cat ::not-a-path 2>&1 | wc`: the producer fails and its diagnostic follows its OUTPUT rather
	// than going to the terminal, so `wc` counts it - a non-zero count where the failing-stage test
	// beside this one gets zero.
	assert!(says(b"1 4 44 44"), "2>&1 folded the diagnostic into the stream: {:?}", core::str::from_utf8(out));
	// THE THREE REFUSALS, each of which used to be RUN as an ordinary command with its operator as
	// a literal argument. Matched on a distinctive phrase of each sentence rather than the whole,
	// so rewording the message does not break the test while dropping it does.
	assert!(says(b"only descriptors 1 and 2"), "`3>&1` is refused by name: {:?}", core::str::from_utf8(out));
	assert!(says(b"change THIS shell"), "a state-mutating builtin in a pipeline is refused: {:?}", core::str::from_utf8(out));
	assert!(says(b"expanded to nothing"), "a redirection target that vanished is refused: {:?}", core::str::from_utf8(out));
	// `cat < motd.txt > copied.txt` on a READ-ONLY archive: the destination cannot be opened, and
	// what this pins is that the refusal reaches the person rather than the pipe.
	assert!(says(b"cannot open for writing"), "an unwritable destination is reported: {:?}", core::str::from_utf8(out));
	// `redirect_in motd.txt | tee teed.txt | wc` TYPED AT THE PROMPT: a three-stage line whose
	// middle stage is the tool under test, on a volume where its destination cannot be
	// opened. Both halves of `tee`'s documented policy are visible in one row - the destination is
	// named as refused, and the stream carries on to the far end.
	assert!(says(b"2 13 83 83"), "tee passed the stream on through a typed line: {:?}", core::str::from_utf8(out));
}

tagged_test!(a_command_word_on_its_own_runs_the_command, [Service, Process, PermissionService, Shell], id = "kernel.applications.a_command_word_on_its_own_runs_the_command", covers = ["bin.permission_manager", "kernel", "services"]);
fn a_command_word_on_its_own_runs_the_command() {
	// REPORTED FROM THE OUTSIDE: `lico` said it was not a command. It is in the tool table, in the
	// help table and in completion, and typing its name got "unknown command" - because the
	// argument-taking shapes matched a command word FOLLOWED BY A SPACE and nothing else, so the
	// name alone matched no shape and fell through to the error at the bottom.
	//
	// It is worst for a tool whose argument is optional, which is exactly the reported one:
	// `lico [DIRECTORY]` opens the working directory when given none, so the ordinary way to start
	// the file manager was the one spelling that did not work. The interactive shapes cannot be
	// typed here - they take the terminal, and this would be reading their redraws - so this drives
	// the same matcher through `which`, whose bare form prints its own usage.
	declare_permission_cohort("kernel.applications.a_command_word_on_its_own_runs_the_command", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let out: &[u8] = &result.shell_read;
	let says = |needle: &[u8]| out.windows(needle.len()).any(|window| window == needle);
	assert!(!says(b"unknown command: which"), "a command word on its own is not an unknown command: {:?}", core::str::from_utf8(out));
	// AND IT RAN, which the absence of an error does not show on its own - a line silently dropped
	// looks identical. This is the tool's own output, so it was launched.
	assert!(says(b"which: usage:"), "the bare command word launched the tool, which answered for itself: {:?}", core::str::from_utf8(out));
}

tagged_test!(merging_the_error_stream_sends_a_stages_diagnostics_down_its_own_edge, [Service, Process, PermissionService], id = "kernel.applications.merging_the_error_stream_sends_a_stages_diagnostics_down_its_own_edge", covers = ["bin.permission_manager", "kernel", "services"]);
fn merging_the_error_stream_sends_a_stages_diagnostics_down_its_own_edge() {
	declare_permission_cohort("kernel.applications.merging_the_error_stream_sends_a_stages_diagnostics_down_its_own_edge", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	assert!(result.merged_read.windows(4).any(|window| window == b"in> "), "the consumer read something: `readln` only prints its prefix for a line it took off its input, got {:?}", core::str::from_utf8(&result.merged_read));
	assert!(result.merged_read.windows(4).any(|window| window == b"cat:"), "and what it read is the PRODUCER'S DIAGNOSTIC, which without the flag goes to the terminal instead: {:?}", core::str::from_utf8(&result.merged_read));
}

tagged_test!(a_governed_pipeline_starts_as_one_transaction_and_carries_data, [Service, Process, PermissionService], id = "kernel.applications.a_governed_pipeline_starts_as_one_transaction_and_carries_data", covers = ["bin.permission_manager", "kernel", "services"]);
fn a_governed_pipeline_starts_as_one_transaction_and_carries_data() {
	// `echo hello | readln` through PermissionManager: two stages, each authorized against
	// its own manifest, the edge between them allocated by the broker, and both released
	// together. `readln` prefixes what it reads with `in> `, so this distinguishes a consumer
	// that actually read its producer's bytes from a producer whose output merely reached the
	// terminal - which is what a pipeline that was never really wired would look like.
	declare_permission_cohort("kernel.applications.a_governed_pipeline_starts_as_one_transaction_and_carries_data", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	assert!(result.pipeline_started, "the broker started the two-stage pipeline");
	// Asserted as "the prefix immediately precedes the payload" rather than as an exact
	// buffer. `echo` writes its text and its newline as separate messages, so `readln` sees
	// two lines and prefixes both; pinning the whole byte sequence would tie this test to how
	// a producer happens to split its writes, which is not what a pipeline promises.
	assert!(result.pipeline_read.windows(9).any(|window| window == b"in> hello"), "readln read echo's bytes through the broker-allocated edge and echoed them behind its own prefix, got {:?}", core::str::from_utf8(&result.pipeline_read));

	// A failing PRODUCER reports to the terminal, and the pipe carries nothing.
	//
	// Every stage but the last writes into an edge, so before the error endpoint existed a stage's
	// diagnostic went to stdout - the edge - and the consumer read it as input. The two assertions
	// are the whole distinction: the message arrives, and it does NOT arrive relayed.
	assert!(result.diagnostic_read.windows(12).any(|window| window == b"cannot open\n"), "a failing stage's diagnostic reaches the terminal, got {:?}", core::str::from_utf8(&result.diagnostic_read));
	assert!(!result.diagnostic_read.windows(8).any(|window| window == b"in> cat:"), "and it went to the terminal rather than down the pipe, where the consumer would have echoed it: {:?}", core::str::from_utf8(&result.diagnostic_read));
}

tagged_test!(a_volume_stats_renames_truncates_and_touches, [Service, Storage, Filesystem], id = "kernel.applications.a_volume_stats_renames_truncates_and_touches", covers = ["libermemfs", "storage"]);
fn a_volume_stats_renames_truncates_and_touches() {
	// The four path verbs the text-processing tools add to the volume contract, over a memory volume that
	// implements all four. Every one of them answered "not implemented" before this milestone, and
	// every caller that wanted a file's size read its whole parent directory to find out.
	let (_volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let mut vol = StorageHarness::start_memory(storage_elf, b"TMPVOL", 65536);

	assert!(vol.write(b"vol://tmp/report", b"0123456789", 0x8101), "seed a file");
	// ONE FILE'S FACTS, without listing its parent.
	assert_eq!(vol.stat(b"vol://tmp/report", 0x8102), Some((10, false)), "stat answers the file's size and that it is not a directory");
	assert_eq!(vol.stat(b"vol://tmp/missing", 0x8103), None, "and a path that is not there is a failure rather than a zero-length file");

	// TRUNCATE both ways: shorter drops the tail, longer zero-extends - and the zeros are the
	// promise, so the extension is read back rather than assumed.
	assert!(vol.truncate(b"vol://tmp/report", 4, 0x8104), "shrinking is accepted");
	assert_eq!(vol.open(b"vol://tmp/report", 0x8105), Some(b"0123".to_vec()), "and the tail is gone");
	assert!(vol.truncate(b"vol://tmp/report", 8, 0x8106), "growing is accepted");
	assert_eq!(vol.open(b"vol://tmp/report", 0x8107), Some(b"0123\0\0\0\0".to_vec()), "and the file grew with zeros, not with whatever memory held");

	// RENAME moves the entry and refuses to destroy: `to` existing is the caller's decision to
	// make with `remove`, not something a rename does quietly.
	assert!(vol.rename(b"vol://tmp/report", b"vol://tmp/final", 0x8108), "a rename within one volume is accepted");
	assert_eq!(vol.stat(b"vol://tmp/report", 0x8109), None, "the old name is gone");
	assert_eq!(vol.open(b"vol://tmp/final", 0x810a), Some(b"0123\0\0\0\0".to_vec()), "and the new name holds the bytes, which were never copied");
	assert!(vol.write(b"vol://tmp/occupied", b"mine", 0x810b), "seed an occupied destination");
	assert!(!vol.rename(b"vol://tmp/final", b"vol://tmp/occupied", 0x810c), "a rename over an existing file is refused");
	assert_eq!(vol.open(b"vol://tmp/occupied", 0x810d), Some(b"mine".to_vec()), "and the file that was in the way is untouched");

	// TOUCH creates only when asked to. The two callers want different things and the flag is how
	// they say which; a silent creation is the failure this refuses.
	assert!(!vol.touch(b"vol://tmp/absent", false, 0x810e), "touch without create over a missing file is a failure");
	assert_eq!(vol.stat(b"vol://tmp/absent", 0x810f), None, "and it created nothing");
	assert!(vol.touch(b"vol://tmp/absent", true, 0x8110), "touch with create makes the file");
	assert_eq!(vol.stat(b"vol://tmp/absent", 0x8111), Some((0, false)), "empty, and it is there");
	assert!(vol.touch(b"vol://tmp/final", true, 0x8112), "touch over an existing file is accepted");
	assert_eq!(vol.open(b"vol://tmp/final", 0x8113), Some(b"0123\0\0\0\0".to_vec()), "and changes not one byte of it");
}

tagged_test!(a_volume_reads_windows_watches_changes_and_publishes_transactions, [Service, Storage, Filesystem], id = "kernel.applications.a_volume_reads_windows_watches_changes_and_publishes_transactions", covers = ["libermemfs", "storage"]);
fn a_volume_reads_windows_watches_changes_and_publishes_transactions() {
	use object::channel::Message;
	let (_volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let mut vol = StorageHarness::start_memory(storage_elf, b"TMPVOL", 65536);
	assert!(vol.write(b"vol://tmp/log", b"abcdefghij", 0x8201), "seed a file");

	// A WINDOW, not the whole file. `open` maps everything, which is no shape at all for a file
	// that does not fit; this is the call `head`, `tail` and `hexdump` are written against.
	assert_eq!(vol.read_window(b"vol://tmp/log", 0, 4, 0x8202), Some(b"abcd".to_vec()), "the first window");
	assert_eq!(vol.read_window(b"vol://tmp/log", 4, 4, 0x8203), Some(b"efgh".to_vec()), "a window from the middle");
	// A SHORT ANSWER IS THE END, not a failure: a reader that loops on this call learns where the
	// file ends from the length it got back rather than by asking a second question.
	assert_eq!(vol.read_window(b"vol://tmp/log", 8, 100, 0x8204), Some(b"ij".to_vec()), "a window that runs past the end delivers what is there");
	assert_eq!(vol.read_window(b"vol://tmp/log", 10, 4, 0x8205), Some(alloc::vec::Vec::new()), "and a window at the end delivers nothing, successfully");
	assert_eq!(vol.read_window(b"vol://tmp/nothing", 0, 4, 0x8206), None, "a path that is not there is still a failure");

	// WATCH: changes that pass through this service, as they happen.
	let events = vol.watch(b"vol://tmp/log", 0x8207).expect("a watch on an existing file is accepted");
	assert!(vol.watch(b"vol://tmp/never", 0x8208).is_none(), "a watch on a path that is not there is refused rather than held forever");
	assert!(vol.write(b"vol://tmp/log", b"changed", 0x8209), "change the watched file");
	for _ in 0..64 {
		vol.pump();
	}
	let event = events.recv().expect("the watcher was told about the change");
	// [seq u32][path lp][kind u8][size u64]
	let path_len = le_u16(&event.bytes, 4) as usize;
	assert_eq!(&event.bytes[6..6 + path_len], b"vol://tmp/log", "the event names the path that changed");
	assert_eq!(event.bytes.get(6 + path_len), Some(&1), "and says it was modified rather than created");
	// A watcher of one file hears nothing about another, which is what makes the stream bounded by
	// what the client asked for rather than by how busy the volume is.
	assert!(vol.write(b"vol://tmp/unrelated", b"other", 0x820a), "change an unwatched file");
	for _ in 0..64 {
		vol.pump();
	}
	assert!(events.recv().is_err(), "a watcher of one path is not told about another");

	// THE TRANSACTIONAL WRITER: nothing is visible until commit, which is what makes a safe save
	// safe and what every client that patches a header needs.
	let session = vol.open_writer(b"vol://tmp/doc", false, 0x8301).expect("a writer session opens");
	let mut write = alloc::vec::Vec::new();
	write.extend_from_slice(&1u16.to_le_bytes());
	write.extend_from_slice(&0x8302u32.to_le_bytes());
	write.extend_from_slice(&5u16.to_le_bytes());
	write.extend_from_slice(b"HDR..");
	assert!(vol.writer_op(&session, write, 0x8302).is_some(), "the session takes bytes");
	assert_eq!(vol.stat(b"vol://tmp/doc", 0x8303), None, "and NOTHING is published while the session is open");
	// A positioned write patches what was staged - the audio-header case, done without rewriting
	// the file or inventing a temporary name.
	let mut patch = alloc::vec::Vec::new();
	patch.extend_from_slice(&2u16.to_le_bytes());
	patch.extend_from_slice(&0x8304u32.to_le_bytes());
	patch.extend_from_slice(&3u64.to_le_bytes());
	patch.extend_from_slice(&2u16.to_le_bytes());
	patch.extend_from_slice(b"ok");
	assert!(vol.writer_op(&session, patch, 0x8304).is_some(), "a positioned write patches the staged bytes");
	let mut commit = alloc::vec::Vec::new();
	commit.extend_from_slice(&5u16.to_le_bytes());
	commit.extend_from_slice(&0x8305u32.to_le_bytes());
	assert!(vol.writer_op(&session, commit, 0x8305).is_some(), "the commit publishes");
	assert_eq!(vol.open(b"vol://tmp/doc", 0x8306), Some(b"HDRok".to_vec()), "and the published file is what the session staged, patch and all");

	// A SESSION THAT NEVER COMMITS LEAVES THE FILE EXACTLY AS IT WAS. This is the property the
	// transaction exists for: a client that dies half way through a save does not truncate the
	// file it was saving.
	assert!(vol.write(b"vol://tmp/keep", b"original", 0x8401), "seed a destination");
	let abandoned = vol.open_writer(b"vol://tmp/keep", false, 0x8402).expect("a second session opens");
	let mut clobber = alloc::vec::Vec::new();
	clobber.extend_from_slice(&1u16.to_le_bytes());
	clobber.extend_from_slice(&0x8403u32.to_le_bytes());
	clobber.extend_from_slice(&7u16.to_le_bytes());
	clobber.extend_from_slice(b"clobber");
	assert!(vol.writer_op(&abandoned, clobber, 0x8403).is_some(), "it takes bytes");
	// One session per path, because two publishing in an order neither chose means the loser's
	// work disappears at the moment it reported success.
	assert!(vol.open_writer(b"vol://tmp/keep", false, 0x8404).is_none(), "a second session over the same path is refused while the first is open");
	core::mem::drop(abandoned);
	for _ in 0..64 {
		vol.pump();
	}
	assert_eq!(vol.open(b"vol://tmp/keep", 0x8405), Some(b"original".to_vec()), "and closing the session without committing left the file as it was");

	// APPEND stages what the file already holds, so the session extends rather than replaces.
	let appender = vol.open_writer(b"vol://tmp/keep", true, 0x8406).expect("an append session opens");
	let mut more = alloc::vec::Vec::new();
	more.extend_from_slice(&1u16.to_le_bytes());
	more.extend_from_slice(&0x8407u32.to_le_bytes());
	more.extend_from_slice(&5u16.to_le_bytes());
	more.extend_from_slice(b" more");
	assert!(vol.writer_op(&appender, more, 0x8407).is_some(), "the append session takes bytes");
	let mut finish = alloc::vec::Vec::new();
	finish.extend_from_slice(&5u16.to_le_bytes());
	finish.extend_from_slice(&0x8408u32.to_le_bytes());
	assert!(vol.writer_op(&appender, finish, 0x8408).is_some(), "and commits");
	assert_eq!(vol.open(b"vol://tmp/keep", 0x8409), Some(b"original more".to_vec()), "which extended the file rather than replacing it");
	let _ = Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new());
}

tagged_test!(
	the_command_tools_run_governed_and_read_in_windows,
	[Service, Process, PermissionService, Storage],
	id = "kernel.applications.the_command_tools_run_governed_and_read_in_windows",
	covers = [
		"bin.cut",
		"bin.grep",
		"bin.head",
		"bin.hexdump",
		"bin.permission_manager",
		"bin.pwd",
		"bin.sort",
		"bin.tail",
		"bin.wc",
		"bin.which",
		"cli",
		"storage",
		"volume-client"
	]
);
fn the_command_tools_run_governed_and_read_in_windows() {
	// Three of the text-processing tools launched by PermissionManager, each with exactly the grants its
	// manifest declares, printing to a stdout the launcher forwarded.
	//
	// `pwd` IS THE INTERESTING ONE: it holds no capability at all and still answers, because a
	// working directory is data the launch context carries rather than authority a service grants.
	// A `pwd` that had to ask a volume where it was could be refused, and would disagree with the
	// shell prompt whenever the two asked at different moments.
	//
	// `wc` and `head` prove the other half: they read `hello.txt` through the BOUNDED `volume.read`
	// window rather than mapping the whole file, which is what makes them usable on a file that
	// does not fit in memory.
	declare_permission_cohort("kernel.applications.the_command_tools_run_governed_and_read_in_windows", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let printed = alloc::string::String::from_utf8_lossy(&result.command_read).into_owned();
	assert!(printed.contains("vol://system"), "pwd printed the working directory it inherited, got {printed:?}");
	// hello.txt is one line of text; `wc` reports lines, words, bytes and scalars followed by the
	// path it counted. Asserting the path and the byte count together is what distinguishes a real
	// count from a tool that printed a row of zeros.
	let expected_bytes = result.expected.len();
	let counted = alloc::format!("{expected_bytes}");
	assert!(printed.contains(&counted), "wc reported hello.txt's {expected_bytes} bytes, got {printed:?}");
	// `head -n 1` prints the file's first line, which for this one-line fixture is the whole of it.
	let first_line = core::str::from_utf8(&result.expected).unwrap_or("").lines().next().unwrap_or("");
	assert!(!first_line.is_empty(), "the fixture has a first line to print");
	assert!(printed.contains(first_line), "head printed the file's first line, got {printed:?}");

	// The rest of the family, each proving the thing it exists for rather than merely running:
	// `hexdump` renders an offset column, `which` resolves a command word to the artifact the
	// launcher would use, `find` walks and matches by name, `grep` counts matching lines, `cut`
	// takes a character range, and `tree` counts what it walked.
	assert!(printed.contains("00000000"), "hexdump rendered its offset column, got {printed:?}");
	// `which` resolves through the PATH the launcher passed in the environment - and it resolves
	// with `stat`, which is why the archive backend had to learn to answer one without a listing.
	// THE RESOLUTION IS A LINE OF ITS OWN, and the assertion says so. `contains` passed against
	// the tool's own diagnostic - "which: tried vol://system/bin/cat.lsexe (absent)" carries the
	// same substring - which is a test that agrees with a tool that found nothing.
	assert!(printed.lines().any(|line| line == "vol://system/bin/cat.lsexe"), "which resolved `cat` through PATH, got {printed:?}");
	// `-c 1-3` is three CHARACTERS of the first line, which for this fixture is its prefix; a `cut`
	// that dropped the range would print the whole line and this would still pass, so the assertion
	// is that the prefix appears WITHOUT the rest on its own line.
	let prefix: alloc::string::String = first_line.chars().take(3).collect();
	assert!(printed.lines().any(|line| line == prefix), "cut printed the first three characters as their own line, got {printed:?}");
	// `grep -c` counts matching lines rather than printing them, and the fixture has one.
	assert!(printed.lines().any(|line| line == "1"), "grep counted the matching line, got {printed:?}");
}

tagged_test!(a_fat_volume_accepts_a_write_as_its_first_operation, [Service, Storage, Filesystem], id = "kernel.applications.a_fat_volume_accepts_a_write_as_its_first_operation", covers = ["fat", "liberfs", "storage"]);
fn a_fat_volume_accepts_a_write_as_its_first_operation() {
	// The FAT backing mounts lazily, and the destination validation added with the write-stream
	// work read `self.fs` directly instead of mounting - so `write vol://media/file` answered
	// `NotFound` when it was the FIRST thing asked of the volume, and started working only after a
	// `list`, `read` or `status` had mounted it as a side effect. A volume that works depending on
	// what you did before it is the kind of fault that gets reported as "sometimes".
	//
	// The order is the whole test: write FIRST, read afterwards.
	let (_volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	// `false`: the image keeps free clusters. `true` fills them, which is how the failed-overwrite
	// test above makes a write fail on purpose - and is what made the first version of this test
	// fail for a reason that had nothing to do with mounting.
	let image = fat16_image(&[(*b"SEED    TXT", b"seed")], false);
	let mut media = StorageHarness::start(storage_elf, b"FATBLOCK", &image, image.len() as u64);
	assert!(media.write(b"vol://media/FIRST.TXT", b"written first", 0x7f01), "a write is accepted as the volume's first operation");
	assert_eq!(media.open(b"vol://media/FIRST.TXT", 0x7f02), Some(b"written first".to_vec()), "and the bytes are there");
}

tagged_test!(the_memory_volumes_serve_files_and_keep_nothing_across_a_restart, [Service, Storage, Filesystem], id = "kernel.applications.the_memory_volumes_serve_files_and_keep_nothing_across_a_restart", covers = ["libermemfs", "storage"]);
fn the_memory_volumes_serve_files_and_keep_nothing_across_a_restart() {
	let (_volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");

	// vol://tmp - capped. It mounts whatever the memory situation, holds only what is stored,
	// and refuses the write that would cross its limit.
	let mut tmp = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(tmp.write(b"vol://tmp/hello", b"from memory", 0x7001), "a memory volume is writable");
	assert_eq!(tmp.open(b"vol://tmp/hello", 0x7002), Some(b"from memory".to_vec()), "what was written reads back");
	assert!(tmp.write(b"vol://tmp/hello", b"replaced", 0x7003), "rewriting replaces rather than appends");
	assert_eq!(tmp.open(b"vol://tmp/hello", 0x7004), Some(b"replaced".to_vec()));
	assert!(!tmp.write(b"vol://tmp/big", &alloc::vec![b'x'; 8192], 0x7005), "a write past the cap is refused");

	// The property no other volume has, and the one a reader would otherwise assume is broken:
	// a restart leaves NOTHING. Every disk-backed volume in this suite reads its files back.
	let mut tmp = tmp.restart(storage_elf);
	assert_eq!(tmp.open(b"vol://tmp/hello", 0x7006), None, "a memory volume is empty after a restart");

	// A write of nearly the whole capacity, through the PUBLIC path - a transferred buffer, the
	// way every real client writes.
	//
	// This is what the reserved policy is for, and until the service stopped copying the payload
	// into its own heap before calling the filesystem it could not be relied on: the copy sat
	// beside the reservation, so writing 4 KiB into a 4 KiB volume needed 8 KiB and the guarantee
	// the volume had taken was unreachable from outside. The service now lends the mapped buffer
	// and the filesystem releases before it copies.
	let mut nearly_full = StorageHarness::start_memory(storage_elf, b"RAMVOL", 4096);
	let payload = alloc::vec![b'p'; 4096 - b"whole".len()];
	assert!(nearly_full.write(b"vol://ram/whole", &payload, 0x7201), "a reserved volume takes a write that fills it");
	assert_eq!(nearly_full.open(b"vol://ram/whole", 0x7202).map(|bytes| bytes.len()), Some(payload.len()), "and reads it back whole");
	// One byte more than the volume holds is refused, not accepted into memory it does not have.
	assert!(!nearly_full.write(b"vol://ram/more", b"x", 0x7203), "a full reserved volume refuses the next write");

	let mut streamed = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(streamed.write(b"vol://tmp/f", b"original contents", 0x7301), "seed the destination");
	assert!(streamed.write_stream(b"vol://tmp/f", &[b"new ", b"contents"], 0x7302, None), "a stream that closes cleanly is written");
	assert_eq!(streamed.open(b"vol://tmp/f", 0x7303), Some(b"new contents".to_vec()), "and the bytes that arrive are the bytes that are stored");

	// A stream that ends ABNORMALLY must not replace the destination with what arrived first.
	//
	// This is the property the backend fixed as its very first defect - a write that cannot be
	// completed leaves the file as it was - and the streaming layer lost again: every abnormal
	// ending looked like the sender finishing, so the prefix already collected was written and
	// the call reported success. Out of memory is the ending that motivated the fix and cannot be
	// forced from a kernel test, because the service grows its own heap; an oversized chunk
	// reaches the same decision and is the reachable substitute.
	assert!(!streamed.write_stream(b"vol://tmp/f", &[b"partial"], 0x7304, Some(8192)), "a stream that ends abnormally is refused");

	// A medium that cannot be written refuses the stream BEFORE it accepts anything.
	//
	// This used to be impossible to express: the backend answered a single `Option<Result<usize>>`
	// where `None` meant "no cheap limit", "read-only" and "cannot validate the path" all at once,
	// so a read-only volume fell through to the caller's fallback ceiling and took up to 64 MiB
	// into memory before anything refused it. The backend now answers with a PLAN, and a refusal
	// is one of the answers.
	//
	// The sender holds its end OPEN and sends nothing, so a reply can only be a decision about the
	// destination. An empty stream would not test this: dropping the sender ends it cleanly and the
	// refusal then comes from the write at the end, exactly as it did before the plan existed.
	// A sender that drips one byte at a time, always inside the idle window, is still ended.
	//
	// The idle deadline is rebuilt after every chunk, so this sender is NEVER idle - it renewed
	// its window forever and held the service with it. The total deadline, fixed when the request
	// arrives and immune to anything the sender does, is what ends it.
	let mut slow = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(slow.stream_slowloris(b"vol://tmp/drip", 0x7306, 400, 4), "a sender that stays just inside the idle window is still given up on");

	assert_eq!(streamed.open(b"vol://tmp/f", 0x7305), Some(b"new contents".to_vec()), "and the destination still holds what it held - no prefix was written");

	// A path that cannot be written is refused before any of it is collected.
	assert!(!streamed.write_stream(b"vol://tmp/missing/f", &[b"x"], 0x7306, None), "an absent parent is refused, not collected");

	// The stream cases live in their own test.
	//
	// They were part of the scenario above until it grew past what an emulated architecture can run
	// inside the suite's thirty-minute budget: five service instances, two clock jumps and two
	// fixture-image builds, on top of everything the original test already did. Both aarch64 and
	// riscv64 timed out on it. Splitting is the fix rather than raising the watchdog, which would
	// only move the same wall further away.
}

tagged_test!(the_memory_volumes_bound_and_answer_streams, [Service, Storage, Filesystem], id = "kernel.applications.the_memory_volumes_bound_and_answer_streams", covers = ["libermemfs", "storage"]);
fn the_memory_volumes_bound_and_answer_streams() {
	let (_volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	// THE POINT OF THE PENDING-STREAM MODEL: another client is served while a stream is open.
	//
	// Receiving a stream synchronously meant one client held the service for the whole transfer -
	// every other client, every volume, the admin endpoint - and three rounds of review answered
	// that with a deadline, which bounds the harm rather than removing it. With the stream as a
	// pending operation the loop returns after every chunk, so this read is answered while the
	// stream is still open and unfinished.
	let mut concurrent = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(concurrent.write(b"vol://tmp/other", b"served", 0x7801), "seed a file for the second request");
	let sender = concurrent.stream_pending(b"vol://tmp/slow", 0x7802);
	assert_eq!(concurrent.open(b"vol://tmp/other", 0x7803), Some(b"served".to_vec()), "a second request is answered while a stream is pending");
	assert!(concurrent.stream_finish(sender, &[b"done"], 0x7802), "and the stream still completes afterwards");
	assert_eq!(concurrent.open(b"vol://tmp/slow", 0x7804), Some(b"done".to_vec()), "with the bytes that were streamed");

	// A sender that opens a stream and says nothing is given up on.
	//
	// The bound is a deadline, and until the harness could move the guest clock this could only be
	// waited out - a hundred thousand scheduler passes advance it by a few hundred ticks, so a
	// thirty-second bound was about a million pumps away. The sender is held OPEN throughout:
	// closing it would end the stream cleanly and test nothing.
	let mut silent = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(silent.stream_idle_until_deadline(b"vol://tmp/quiet", 0x7701, 8_000), "a stream that says nothing is dropped once its deadline passes");
	assert!(silent.write(b"vol://tmp/after", b"x", 0x7702), "and the service serves the next client");

	// A client that vanishes mid-stream takes its pending write with it.
	//
	// The pending write remembered the channel to answer on as a bare handle, and nothing tied the
	// two together: removing the client left the write collecting, holding the one pending slot and
	// the volume's memory, ready to commit a file for a caller that no longer existed and to answer
	// through a handle that had been closed. Today that send only fails; the day handle numbers are
	// reused it would answer the wrong client. The proof is that the NEXT stream gets the slot.
	let mut orphan = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(orphan.stream_orphaned_by_client(b"vol://tmp/orphan", 0x7b01), "a pending write is given up with the client that asked for it");
	assert_eq!(orphan.open(b"vol://tmp/orphan", 0x7b03), None, "and nothing was committed for a caller that had gone");

	// A client that asks and never listens does not get to hold the service.
	//
	// Every answer is bounded now, not only the typed dispatch: the heartbeat, both `CONNECT`
	// forms and the two refusals answered through an unbounded send, so a queue full of unread
	// `PONG`s stopped everyone. The clock is moved past the reply deadline, because the bound is a
	// deadline and waiting one out honestly would take about a million scheduler passes.
	let mut flood = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(flood.heartbeat_flood_from_silent_client(0x7c01, 2_000), "a client that never reads its heartbeat replies is dropped, not waited for");

	// And the client that CANNOT be dropped, whose next request is a listing.
	//
	// Bounding each answer stopped the permanent stop and left starvation behind it: a client that
	// stopped reading still has a queue full of requests, and each one cost the whole service
	// another reply deadline. A subclient is dropped on its first stall and its backlog goes with
	// it; the root is never dropped, because closing it ends the service - so a root that stopped
	// listening held everyone up, one deadline per queued request. The waiting is what costs other
	// people, so a client known not to be reading is answered once and abandoned.
	let mut listing_flood = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(listing_flood.root_lists_after_filling_its_reply_queue(0x7c11, 2_000), "a client that stopped reading must cost its own progress and nobody else's");

	// The client table has a ceiling, and reaching it is a refusal rather than an abort.
	//
	// There was neither: every `CONNECT` pushed into an unbounded `Vec` through an infallible
	// allocation, so any holder of the service capability could grow it until the handle table or
	// the heap gave out - and the allocator's answer to running out is to end the process. A
	// service hardened against one client's stalls all the way through this milestone could still
	// be killed by a client that simply asks a lot.
	let mut crowd = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	// The attempt bound comes from the same stated limit the service derives its ceiling from, so
	// the two cannot drift apart. It was 160, chosen when the ceiling was a hand-picked 64; the
	// ceiling is now `MAX_WAIT_SET_MEMBERS - 2`, and a fixed 160 would simply never reach it.
	let granted = crowd.connect_until_refused(abi::MAX_WAIT_SET_MEMBERS + 8).expect("the table has a ceiling and the service says so");
	assert!(granted > 16, "the ceiling is far above what the system actually opens: {granted}");
	assert!(granted <= abi::MAX_WAIT_SET_MEMBERS, "and no higher than the wait set can hold: {granted}");
	assert!(crowd.write(b"vol://tmp/after-crowd", b"x", 0x7c21), "and the service is still serving after refusing");

	// A stream handle the service cannot wait on is refused before it reaches the wait set.
	//
	// READ but no WAIT: every wait on it fails immediately, and a loop that retries on error spins
	// until the deadline serving nobody. The refusal has to happen where it costs a parse.
	let mut rights = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(rights.stream_with_rights(b"vol://tmp/nowait", 0x7a01, object::rights::Rights::READ), "a stream handle without WAIT is refused");
	assert!(rights.write(b"vol://tmp/after", b"x", 0x7a02), "and the service is still serving afterwards");

	// A refused write must not cost the service a handle.
	//
	// The ordinary write takes a buffer capability, and validation used to happen BEFORE the guard
	// that closes it, so every `?` on the way out left one behind. Nothing visible happens: the
	// service keeps answering, one handle poorer each time, until its table is full and every later
	// request fails for a reason unrelated to what caused it. Only a count taken before and after
	// shows it.
	let mut leaky = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(leaky.write(b"vol://tmp/real", b"x", 0x7501), "a good write still works");
	let before = leaky.handle_count();
	for i in 0..32u32 {
		// A path inside a FILE, which cannot be a directory: refused after the buffer arrives.
		assert!(!leaky.write(b"vol://tmp/real/under-a-file", b"y", 0x7510 + i), "a bad write is refused");
	}
	assert_eq!(leaky.handle_count(), before, "thirty-two refused writes cost the service no handles");
	assert!(leaky.write(b"vol://tmp/second", b"z", 0x7540), "and the service still works afterwards");

	let mut readonly = StorageHarness::start_archive(storage_elf);
	assert!(readonly.stream_refused_before_sending(b"vol://system/anything", 0x7305), "a stream to a read-only volume is refused before the sender offers a byte");

	// vol://ram - reserved. Same filesystem, same operations; the difference is only that its
	// memory was taken at mount, which is why a write cannot fail for want of memory here.
	let mut ram = StorageHarness::start_memory(storage_elf, b"RAMVOL", 4096);
	assert!(ram.write(b"vol://ram/state", b"reserved", 0x7101), "the reserved volume is writable");
	assert_eq!(ram.open(b"vol://ram/state", 0x7102), Some(b"reserved".to_vec()));
	assert_eq!(ram.open(b"vol://tmp/hello", 0x7103), None, "the two volumes are separate");
}

tagged_test!(a_full_volume_says_it_is_full_rather_than_asking_for_a_retry, [Service, Storage, Filesystem], id = "kernel.applications.a_full_volume_says_it_is_full_rather_than_asking_for_a_retry", covers = ["libermemfs", "storage"]);
fn a_full_volume_says_it_is_full_rather_than_asking_for_a_retry() {
	// The test beside this one already proves a full volume REFUSES the next write. What it cannot
	// see is what the refusal says, because it reads a bool - and for every volume in this system
	// the answer was `again`, "try again, it may work later", which on a volume with no room left
	// is advice that leads nowhere. `fs-core` has told `no-space` and `no-memory` apart since it
	// existed; the service boundary flattened both into one retry, with a comment saying it did so
	// because the protocol had no finer word. IDL-006 gave it every one of them.
	let (_volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let mut ram = StorageHarness::start_memory(storage_elf, b"RAMVOL", 4096);

	assert!(ram.write(b"vol://ram/kept", b"written before the volume filled up", 0x7401), "the volume takes a first write");
	let payload = alloc::vec![b'f'; 4096];
	assert_eq!(ram.write_result(b"vol://ram/toobig", &payload, 0x7402), Some(Err(NO_SPACE)), "a write past the end of the volume is refused AS OUT OF SPACE");

	// AND NOTHING ELSE CHANGED. A refusal that took the earlier file with it, or left the service
	// unable to answer, would be a worse failure than the wrong error code - and both are what an
	// out-of-space path is most likely to get wrong, because it fails halfway through its work.
	assert_eq!(ram.open(b"vol://ram/kept", 0x7403), Some(b"written before the volume filled up".to_vec()), "the write that came before is intact");
	assert_eq!(ram.open(b"vol://ram/toobig", 0x7404), None, "the write that was refused left nothing behind");
	assert!(ram.write(b"vol://ram/small", b"x", 0x7405), "the service still takes a write that fits");

	// The name is not the reason. An unusable name is `invalid`, not `no-space`, and a mapping that
	// answered `no-space` for everything would pass every assertion above.
	let overlong: alloc::vec::Vec<u8> = b"vol://ram/".iter().copied().chain(core::iter::repeat(b'n').take(300)).collect();
	assert_eq!(ram.write_result(&overlong, b"x", 0x7406), Some(Err(INVALID)), "a name too long for the volume is still refused as a bad name");
}

// The two `base.error` codes this file asserts on, as the bytes they travel as. Named here because
// `8` in an assertion says nothing about what it means.
const NO_SPACE: u8 = 8;
const INVALID: u8 = 2;

// The stream cases that cost real time under emulation.
//
// Tagged `Slow`, so the default run skips them and `--tags slow` includes them. They are here
// because they are expensive by construction rather than by accident: eighty round trips to fill a
// channel queue, two service instances each copying a multi-megabyte volume image, and eight
// connect-and-hang-up cycles. On x86_64 that is seconds; under TCG it is most of the suite's
// thirty-minute budget, and it timed out aarch64 and riscv64 twice - once as part of a larger test
// and once on its own.
//
// Splitting by COST rather than by subject is deliberate. The cheap half of these cases proves the
// same properties on every architecture; the expensive half proves them again at a scale only a
// fast target can afford.
tagged_test!(the_memory_volumes_bound_expensive_streams, [Service, Storage, Filesystem, Slow], id = "kernel.applications.the_memory_volumes_bound_expensive_streams", covers = ["libermemfs", "storage"]);
fn the_memory_volumes_bound_expensive_streams() {
	let (_volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");

	// An ordinary write LARGER than the streaming ceiling reaches the disk.
	//
	// A 16 MiB default was once returned for every backend that did not answer for a path, so a
	// write bigger than that was refused for a limit invented on behalf of streaming - by a volume
	// with room for it. The backend answers for itself now, and only a STREAM is bounded, because
	// there the service holds the bytes before the filesystem sees them.
	//
	// Affordable because the volume is EMPTY: formatting costs a B-tree walk per file, not per
	// megabyte, so a 32 MiB volume with nothing in it is as cheap to build as a small one.
	{
		let mut big = StorageHarness::start_empty(storage_elf, 32 * 1024 * 1024);
		let payload = alloc::vec![b'w'; 17 * 1024 * 1024];
		assert!(big.write(b"vol://system/large", &payload, 0x7b01), "a 17 MiB write is not refused for a 16 MiB limit that belongs to nothing");
		assert_eq!(big.open(b"vol://system/large", 0x7b02).map(|bytes| bytes.len()), Some(payload.len()), "and it reads back whole");
	}

	// A listing nobody reads must not stop the service either.
	//
	// Past the channel's 64-message queue the send blocks, and an unbounded one held StorageService
	// there permanently - the same defect as a silent sender, in the direction that had no bound at
	// all. Eighty entries so the queue actually fills: with two, the send never blocks and the test
	// would pass with the bound removed.
	let mut listed = StorageHarness::start_memory(storage_elf, b"TMPVOL", 16 * 1024);
	for i in 0..80u32 {
		let mut path = b"vol://tmp/f".to_vec();
		path.extend_from_slice(alloc::format!("{i}").as_bytes());
		assert!(listed.write(&path, b"x", 0x7710 + i), "seed entry {i}");
	}
	let idle_consumer = listed.list_without_reading(b"vol://tmp", 0x7780);
	assert!(idle_consumer.is_some(), "the listing hands back a consumer");
	// NO clock advance. The listing is produced between passes of the serve loop, so a consumer
	// that stops reading costs one pass rather than the service - it does not have to be given up
	// on first. An earlier version of this test needed the clock moved past the send deadline,
	// which is what "bounded" looked like before it became "not blocking".
	assert_eq!(listed.open(b"vol://tmp/f0", 0x7781), Some(b"x".to_vec()), "the service serves other clients while a listing goes unread");
	drop(idle_consumer);

	// A live import that cannot be completed is refused, not served in part.
	//
	// The medium is read-only, so its volume is copied into memory at boot; a copy that fails half
	// way leaves a system missing executables. Reporting that as healthy is worse than not coming
	// up at all, because nothing downstream can tell the difference. The whole image comes up; the
	// same image cut short does not.
	{
		let volume = volume_package_bytes().expect("volume package module not found");
		let whole = StorageHarness::fixture_image(volume);
		assert!(StorageHarness::live_volume_comes_up(storage_elf, &whole), "a complete live volume mounts");
		let cut = whole.len() * 3 / 5;
		assert!(!StorageHarness::live_volume_comes_up(storage_elf, &whole[..cut]), "one cut short is refused rather than served with holes in it");
	}

	// A client that hangs up between asking for a listing and being answered.
	//
	// The service mints a consumer and hands it over; that send was unchecked, so when the client
	// was gone the handle leaked AND the producer kept a live peer nobody would read, which blocked
	// the next send on it forever. Both are invisible from outside - the service simply stops - so
	// the test is that it still answers afterwards, and that it costs no handles.
	let mut hangup = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
	assert!(hangup.write(b"vol://tmp/here", b"still here", 0x7901), "seed a file");
	let before = hangup.handle_count();
	// Three rather than eight: each is a connect, a request and five hundred pumps, and under
	// emulation that adds up. One would prove the leak; three prove it is not a fluke.
	for i in 0..3u32 {
		hangup.list_then_hang_up(b"vol://tmp", 0x7910 + i);
	}
	assert_eq!(hangup.open(b"vol://tmp/here", 0x7920), Some(b"still here".to_vec()), "the service survives a client that hangs up mid-listing");
	// EXACTLY the same count. A tolerance here would have admitted one leak per hang-up, which is
	// the whole defect - the first version of this assertion allowed +8 for eight hang-ups and
	// passed with the fix removed.
	assert_eq!(hangup.handle_count(), before, "and leaks no handle when the client is gone");
}

tagged_test!(a_services_round_trip_against_its_client_count, [Service, Storage, Stress], id = "kernel.applications.a_services_round_trip_against_its_client_count", covers = ["kernel"]);
fn a_services_round_trip_against_its_client_count() {
	// The measurement taken FIRST, before anything touches the serve loop.
	//
	// What that milestone fixes is a slope: `wait_any` takes a fresh array of handles on every call,
	// so the kernel registers a waiter on every channel in it and takes them all out again - once
	// per pass, for as long as the service runs. The cost of answering one client therefore grows
	// with how many others are connected.
	//
	// It was known by its symptom rather than its size: finding a client ceiling a test could reach
	// took several attempts, and `MAX_CLIENTS` ended up at 64 because that is where the service is
	// still brisk. This prints the number instead. It does not ASSERT a slope - a wall-clock figure
	// on an emulated guest is not something to fail a build over, and this milestone has already
	// retired three tests that asserted numbers they did not own - it puts the three figures in the
	// log so a change to the loop can be judged against them rather than guessed at.
	let (_volume, package) = scenario_packages().expect("boot modules should be present");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage_service.lsexe");
	for crowd in [4usize, 32, 62, 254] {
		let mut harness = StorageHarness::start_memory(storage_elf, b"TMPVOL", 4096);
		let ns = harness.round_trip_ns_with_crowd(crowd, 20);
		crate::serial_println!("storage-roundtrip-perf: clients={crowd} ns-per-round-trip={ns}");
	}
}

// The fixture boundary itself. These drive the REAL state machine on cells of their own,
// so they never poison a class a cohort consumer will ask for - which is why they can live in the
// ordinary suite and run in every full sweep rather than only when someone remembers them.
//
// They are not members of the permission cohort and declare no cohort: what they exercise is the
// machine, not PermissionManager.
tagged_test!(an_injected_fixture_setup_failure_stays_failed_for_the_whole_run, [Service, Process, PermissionService], id = "kernel.applications.an_injected_fixture_setup_failure_stays_failed_for_the_whole_run", covers = ["kernel"]);
fn an_injected_fixture_setup_failure_stays_failed_for_the_whole_run() {
	for cohort in [PermissionCohort::Base, PermissionCohort::Scoped] {
		let cell = permission_fixture_injection_cell(cohort);
		let first = permission_result_for_regression(cell, || Err("injected setup failure"));
		assert_eq!(first.err(), Some("injected setup failure"), "the requesting test is told what went wrong, verbatim");
		// AND THE NEXT CONSUMER GETS THE SAME ANSWER. A second attempt would be retry-shopping: the
		// setup that failed is the one every consumer of this class needs, and a different result
		// from a second try is not evidence about anything. The builder that must not run again is
		// proved by handing this one a builder that would succeed.
		let second = permission_result_for_regression(cell, || Ok(empty_permission_result()));
		assert_eq!(second.err(), Some("injected setup failure"), "a failed class stays failed and does not rebuild");
	}
}

tagged_test!(a_consumer_that_collides_with_the_builder_is_refused_rather_than_given_a_partial_result, [Service, Process, PermissionService], id = "kernel.applications.a_consumer_that_collides_with_the_builder_is_refused_rather_than_given_a_partial_result", covers = ["kernel"]);
fn a_consumer_that_collides_with_the_builder_is_refused_rather_than_given_a_partial_result() {
	let cell = permission_fixture_collision_cell();
	// The collision, forced from inside the builder: while this one is building, the cell is
	// `Building`, and a second consumer arriving now must be refused rather than handed anything.
	let mut collided = None;
	let built = permission_result_for_regression(cell, || {
		collided = Some(permission_result_for_regression(cell, || Ok(empty_permission_result())));
		Ok(empty_permission_result())
	});
	let collided = collided.expect("the inner consumer ran while the cell was Building");
	assert!(collided.is_err(), "a consumer arriving mid-build is refused, never given a partly initialized result");
	// AND THE BUILDER STILL REACHES A TERMINAL STATE. Stranding `Building` is the failure mode this
	// machine is shaped to avoid: every later consumer would be refused forever.
	assert!(built.is_ok(), "the builder published its result despite the collision");
	let after = permission_result_for_regression(cell, || Err("this builder must not run"));
	assert!(after.is_ok(), "the cell is Ready afterwards, not stranded in Building");
}

tagged_test!(the_governed_kill_receives_its_session_client_and_signals_a_job, [Service, Process, PermissionService], id = "kernel.applications.the_governed_kill_receives_its_session_client_and_signals_a_job", covers = ["bin.permission_manager", "bin.kill", "kernel", "services"]);
fn the_governed_kill_receives_its_session_client_and_signals_a_job() {
	// `kill` is granted exactly `session` and reads it by name. The fixture plays the session: the
	// job-signal request that arrives on the session's server end is the proof the grant was live
	// and delivered under the right tag - a `kill` that received nothing there says "no session"
	// and exits, and one that received the wrong client sends its request somewhere else.
	declare_permission_cohort("kernel.applications.the_governed_kill_receives_its_session_client_and_signals_a_job", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let request = &result.kill_request;
	assert!(request.len() >= 11, "kill's job-signal request is a complete typed request, got {request:?}");
	assert_eq!(u16::from_le_bytes([request[0], request[1]]), 12, "kill asked the session to SIGNAL a job (op 12), not something else");
	assert_eq!(u32::from_le_bytes([request[6], request[7], request[8], request[9]]), 1, "kill named job 1, the one it was told to");
	assert_eq!(request[10], 1, "kill asked for `kill` (the second signal kind), which is what `--kill` means");
	let printed = alloc::string::String::from_utf8_lossy(&result.kill_read).into_owned();
	assert!(printed.contains("killed job 1 sleep"), "kill reported the job the session answered with, got {printed:?}");
	assert!(!printed.contains("no session"), "kill did not fall back to its no-session refusal, got {printed:?}");
}

tagged_test!(the_governed_lsdev_receives_the_policy_endpoint_and_its_config_read_stays_aligned, [Service, Process, PermissionService], id = "kernel.applications.the_governed_lsdev_receives_the_policy_endpoint_and_its_config_read_stays_aligned", covers = ["bin.permission_manager", "bin.lsdev", "kernel", "services"]);
fn the_governed_lsdev_receives_the_policy_endpoint_and_its_config_read_stays_aligned() {
	// `lsdev` reads DEVICE, DEVPOLICY and CONFIG by position. A manager that skipped the policy
	// grant handed it the configuration client under the policy tag, and the read after it took
	// the message that was actually next - which is how this defect presented. `--incident 0` asks
	// the policy endpoint first and falls back to a configuration read when that endpoint goes
	// away, so both the policy request and the config request have to arrive where the fixture
	// serves them, in that order.
	declare_permission_cohort("kernel.applications.the_governed_lsdev_receives_the_policy_endpoint_and_its_config_read_stays_aligned", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let policy = &result.lsdev_policy_request;
	assert!(policy.len() >= 10, "lsdev's policy request is a complete typed request, got {policy:?}");
	assert_eq!(u16::from_le_bytes([policy[0], policy[1]]), 3, "lsdev asked its policy endpoint for the INCIDENT (op 3), so the grant under DEVPOLICY was the policy endpoint");
	assert_eq!(u32::from_le_bytes([policy[6], policy[7], policy[8], policy[9]]), 0, "lsdev asked about row 0, the row it was given");
	let config = &result.lsdev_config_request;
	assert!(config.len() >= 6, "lsdev's configuration read is a complete typed request, got {config:?}");
	assert_eq!(u16::from_le_bytes([config[0], config[1]]), 2, "lsdev LISTED the configuration (op 2) on the connection it received under CONFIG - the read downstream of the policy tag is still aligned");
	let printed = alloc::string::String::from_utf8_lossy(&result.lsdev_read).into_owned();
	assert!(printed.contains("no incident is stored for any device"), "lsdev reported the empty persisted store it read through its aligned config grant, got {printed:?}");
	assert!(!printed.contains("no device-policy authority"), "lsdev did not report a missing policy grant, got {printed:?}");
}

tagged_test!(a_group_release_across_two_connections_is_refused_and_starts_nothing, [Service, Process, PermissionService, ProcessService], id = "kernel.applications.a_group_release_across_two_connections_is_refused_and_starts_nothing", covers = ["bin.permission_manager", "bin.process_service", "kernel", "services"]);
fn a_group_release_across_two_connections_is_refused_and_starts_nothing() {
	// The positive rule is that a pipeline is prepared, sealed and group-released on ONE connection.
	// This is its negative against the real ProcessService: two connections are two owners, and a
	// group release naming a launch prepared on the other one is refused with nothing started.
	declare_permission_cohort("kernel.applications.a_group_release_across_two_connections_is_refused_and_starts_nothing", PermissionCohort::Base);
	let result = permission_scenario_result(PermissionCohort::Base).expect("the governed tool scenario should run");
	let reply = &result.cross_owner_release;
	assert!(reply.len() >= 6, "ProcessService answered the cross-owner group release with a typed reply, got {reply:?}");
	assert_eq!(reply[4], 1, "the cross-owner group release was ANSWERED rather than faulted: a refusal is a policy answer, got {reply:?}");
	assert_eq!(reply[5], 0, "the cross-owner group release was REFUSED (false), because one koid belonged to the other connection");
	assert_eq!(result.cross_owner_cancels, alloc::vec![true, true], "each owner could still cancel its own prepared launch afterwards - the refusal took nothing");
	for name in ["echo", "readln"] {
		assert!(!result.cross_owner_listed.iter().any(|listed| listed.starts_with(name)), "{name} never ran and its cancelled record is gone, but the process list still names it: {:?}", result.cross_owner_listed);
	}
}

tagged_test!(a_launch_transaction_rolls_back_on_every_fault, [Service, Process, PermissionService, Slow], id = "kernel.applications.a_launch_transaction_rolls_back_on_every_fault", covers = ["bin.permission_manager", "kernel", "services"]);
fn a_launch_transaction_rolls_back_on_every_fault() {
	// Every way a launch transaction can end is driven here, with the fixture playing
	// ProcessService, and what is asserted is the EFFECT: which requests the manager made
	// afterwards, whether the process it had been handed was killed, and that every handle it took
	// came back to the fixture's domain. The op numbers are ProcessService's: 6 prepare, 10
	// bounded prepare, 7 release, 8 group release, 9 cancel, 2 list; the reserved CONNECT is
	// `abi::CONNECT_OP` on the root, which is connection 0.
	let report = run_permission_fault_scenario().expect("the fault scenario should run");
	// THE GUARD'S BASELINE FIRST: a stdout capability without `send` is refused by the generated
	// `@rights` dispatch, reported as the schema's own `denied`, and the handle it carried is closed
	// - eight times over, because one leaked capability per refused request is the shape of the
	// defect this asserts against.
	assert_eq!(report.rights_denials.len(), 8, "every refused request was observed");
	for (attempt, (reply, before, after)) in report.rights_denials.iter().enumerate() {
		assert!(reply.len() >= 6 && reply[4] == 0 && reply[5] == 0, "attempt {attempt}: refused with `denied` by the generated guard, got {reply:?}");
		assert_eq!(after, before, "attempt {attempt}: the refused request's capability was closed, so the domain's handle count is back at its baseline");
	}
	let cases = report.cases;
	let connect = abi::CONNECT_OP;
	let error_of = |reply: &[u8]| -> Option<u8> { if reply.len() >= 6 && reply[4] == 0 { Some(reply[5]) } else { None } };
	let ops_on = |case: &FaultCase, connection: usize| -> alloc::vec::Vec<u16> { case.requests.iter().filter(|(index, _)| *index == connection).map(|(_, op)| *op).collect() };
	let after = |case: &FaultCase, op: u16| -> alloc::vec::Vec<(usize, u16)> {
		let at = case.requests.iter().position(|(_, seen)| *seen == op).map(|at| at + 1).unwrap_or(case.requests.len());
		case.requests[at..].to_vec()
	};
	for case in &cases {
		let label = case.label;
		assert_eq!(case.handles_after, case.handles_before, "{label}: every handle the manager took for the transaction came back");
		match label {
			"mint refused" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: a mint that fails is a pre-start refusal, reported as not-found");
				assert_eq!(case.requests, alloc::vec![(0, connect)], "{label}: nothing was asked beyond the refused CONNECT - there is no record anywhere to cancel");
			}
			"prepare refused" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: reported as not-found");
				assert_eq!(ops_on(case, 1), alloc::vec![6], "{label}: a typed refusal prepared nothing, so nothing is cancelled on the connection");
			}
			"prepare reply lost" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: reported as a launch that did not happen");
				assert_eq!(ops_on(case, 1), alloc::vec![6], "{label}: nothing more is asked on a connection whose peer went away - dropping it is the recovery");
			}
			"prepare reply garbled, then late" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: a reply the manager could not read is a launch that did not happen");
				assert_eq!(ops_on(case, 1), alloc::vec![6], "{label}: nothing more is asked on the connection that answered garbage");
				assert_eq!(case.late_reply_delivered, Some(false), "{label}: the late reply landed on a dead endpoint - the manager had closed the connection rather than waiting to take it as the next answer");
			}
			"grant fails after prepare" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: reported as a launch that did not happen");
				assert_eq!(ops_on(case, 1), alloc::vec![6, 9], "{label}: the prepared launch was CANCELLED by name on its own connection before the connection closed");
				assert_eq!(case.killed, alloc::vec![false], "{label}: a launch that never ran is not killed, it is cancelled");
			}
			"bounded prepare, then a grant fails" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: reported as a launch that did not happen");
				assert_eq!(ops_on(case, 1), alloc::vec![10, 9], "{label}: the bounded tool is PREPARED under its limit (op 10, never the live bounded launch), and a grant that cannot be delivered - the prepared launch's bootstrap end is gone - cancels it; no release was ever asked for");
				assert_eq!(case.killed, alloc::vec![false], "{label}: a launch that never ran is not killed, it is cancelled");
			}
			"selected-file grant fails after prepare" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: reported as a launch that did not happen");
				assert_eq!(ops_on(case, 1), alloc::vec![6, 9], "{label}: the selected-file path cancels its prepared launch when the file cannot be minted");
				assert_eq!(case.killed, alloc::vec![false], "{label}: nothing ran, nothing is killed");
			}
			"release refused" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: a pre-start refusal is reported as not-found");
				assert_eq!(ops_on(case, 1), alloc::vec![6, 7, 9], "{label}: a refused release is followed by a cancel on the same connection, and nothing else");
				assert_eq!(case.killed, alloc::vec![false], "{label}: nothing ran, nothing is killed");
			}
			"release start failed" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: a post-removal start failure ran nothing and is reported as not-found");
				assert_eq!(ops_on(case, 1), alloc::vec![6, 7, 9], "{label}: the record the service forgot is cancelled anyway, which the service answers harmlessly");
				assert_eq!(case.killed, alloc::vec![false], "{label}: a thread that failed to start never ran, so the process is not killed");
			}
			"release reply lost" => {
				assert_eq!(error_of(&case.reply), Some(12), "{label}: a release whose reply was lost is reported as COMMIT-UNCERTAIN, not as a refusal");
				assert_eq!(ops_on(case, 1), alloc::vec![6, 7], "{label}: nothing more is asked on the connection that lost the reply");
				assert_eq!(case.killed, alloc::vec![true], "{label}: the program that may have been running was KILLED through the retained task");
				assert!(after(case, 7).contains(&(0, 2)), "{label}: the manager asked for a reap (list on the root) after the recovery, got {:?}", case.requests);
			}
			"group release refused" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: a pre-commit group refusal is reported as not-found - no stage ran");
				assert_eq!(ops_on(case, 1), alloc::vec![6, 6, 8, 9, 9], "{label}: both stages were prepared on ONE connection, released as a group there, and both cancelled there when the group was refused");
				assert_eq!(case.killed, alloc::vec![false, false], "{label}: no stage ran, so no stage is killed");
			}
			"group release partial" => {
				assert_eq!(error_of(&case.reply), Some(12), "{label}: a partial commit is reported as COMMIT-UNCERTAIN, never relabelled as a refusal");
				assert!(ops_on(case, 1).starts_with(&[6, 6, 8]), "{label}: both stages prepared on one connection and group-released there, got {:?}", case.requests);
				assert_eq!(case.killed, alloc::vec![true, true], "{label}: every member that may have started was killed through the group sealed before the release");
				assert!(after(case, 8).contains(&(0, 2)), "{label}: the manager asked for a reap after the recovery, got {:?}", case.requests);
			}
			"group release reply lost" => {
				assert_eq!(error_of(&case.reply), Some(12), "{label}: a lost group-release reply is COMMIT-UNCERTAIN");
				assert_eq!(ops_on(case, 1), alloc::vec![6, 6, 8], "{label}: nothing more is asked on the connection that lost the reply");
				assert_eq!(case.killed, alloc::vec![true, true], "{label}: every member was killed through the group handle minted over the PREPARED members");
			}
			"group creation fails" => {
				assert_eq!(error_of(&case.reply), Some(1), "{label}: a group that cannot be created is an ordinary pre-commit refusal");
				assert_eq!(ops_on(case, 1), alloc::vec![6, 6, 9, 9], "{label}: no release was attempted - the seal comes first - and both prepared stages were cancelled");
				assert_eq!(case.killed, alloc::vec![false, false], "{label}: no stage ran");
				assert!(!crate::syscall::FAIL_NEXT_GROUP_CREATE.load(core::sync::atomic::Ordering::Acquire), "{label}: the one-shot kernel fault was consumed by the group creation it was armed for");
			}
			"pipeline committed" => {
				assert!(case.reply.len() >= 5 && case.reply[4] == 1, "{label}: the healthy pipeline was answered with its group, got {:?}", case.reply);
				assert_eq!(ops_on(case, 1), alloc::vec![6, 6, 8], "{label}: prepare, prepare, one group release - and no cancel on the success path");
			}
			other => panic!("an unasserted fault case: {other}"),
		}
	}
	assert_eq!(cases.len(), 15, "every scripted case was run and asserted");
}

tagged_test!(the_text_stack_draws_its_corpus_to_the_analytic_oracle, [Text, Service, Storage, Slow], id = "kernel.applications.the_text_stack_draws_its_corpus_to_the_analytic_oracle", covers = ["bin.textconf", "bin.font_catalogue", "kernel", "services"]);
// THE THREE-ARCHITECTURE CLAIM, MADE WHERE IT CAN BE CHECKED. "The host tests pass on all three
// architectures" has no executable meaning: a host test runs once, on the machine that built the
// image. What the claim is about is the text stack running on the TARGET - the same shaping, the
// same layout, the same rasteriser arithmetic - so this runs the staged `textconf` inside a booted
// guest and reads its verdict.
//
// AND IT IS GOVERNED END TO END. The catalogue holds ONE read-only directory client and the program
// holds ONE capability - the catalogue - so the face reaches the rasteriser along the path an
// application would take and along no other. A test that handed the program its font bytes would
// have proved the arithmetic and nothing about the system.
//
// WHAT IT COMPARES AGAINST IS GEOMETRY, not a captured image: every glyph the program draws is made of
// axis-aligned rectangles, so each pixel's coverage is an exact product of two overlaps, which the
// program computes from the outline the face declares. A baseline captured from `soft2d` would agree
// with `soft2d` by construction.
//
// AND THE SCRIPTS THE CLAIM IS ABOUT ARE IN IT. The staged last-resort face draws every code point as
// one box and carries no layout tables, so a string of it proves nothing about shaping. Two faces of
// the authored conformance corpus are therefore INSTALLED here - into the font directory of this
// test's own copy of the volume, with their declarations, before the catalogue starts - and the
// program shapes Arabic, Devanagari, Thai and a paragraph of two directions with them, compares every
// glyph with the corpus the host gate reads, and draws each against the same kind of oracle. The faces
// are this test's and no image's: a shipping volume never holds a face that exercises Thai stacking.
fn the_text_stack_draws_its_corpus_to_the_analytic_oracle() {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	// THE CORPUS FACES, as `font-gen` writes them and the host gate pins them, each with the declaration
	// the catalogue requires beside a face before it will publish it.
	const CORPUS: [(&[u8], &[u8]); 4] = [
		(b"vol://system/share/fonts/conformance-alpha.ttf", include_bytes!("../../tests/fonts/conformance-alpha.ttf")),
		(b"vol://system/share/fonts/conformance-alpha.ttf.face", include_bytes!("../../tests/fonts/conformance-alpha.ttf.face")),
		(b"vol://system/share/fonts/conformance-complex.ttf", include_bytes!("../../tests/fonts/conformance-complex.ttf")),
		(b"vol://system/share/fonts/conformance-complex.ttf.face", include_bytes!("../../tests/fonts/conformance-complex.ttf.face")),
	];
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let catalogue_elf = program_elf(&package, volume, b"font_catalogue").expect("font_catalogue in the package or volume");
	let textconf_elf = program_elf(&package, volume, b"textconf").expect("textconf in the package or volume");
	let mut storage = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	// INSTALLED BEFORE THE CATALOGUE STARTS, so its first scan publishes them: what is under test is the
	// shaping on the target, not how soon a watch notices a face.
	for (index, (path, bytes)) in CORPUS.iter().enumerate() {
		assert!(storage.write(path, bytes, 0xf0_0100 + index as u32), "the corpus file {} was installed into this test's volume", core::str::from_utf8(path).unwrap_or("?"));
	}

	// THE CATALOGUE'S WHOLE AUTHORITY. `writable: false` is not decoration: a read-only directory
	// scope refuses the mutating operations by name, which is what lets a service that reads faces
	// hold nothing that could change them.
	let fontdir = storage.open_directory_scope(b"vol://system/share/fonts", false);
	let (catalogue_boot_kernel, catalogue_boot_user) = Channel::create();
	let (admin_server, _admin_client) = Channel::create();
	let (serve_server, serve_client) = Channel::create();
	// THE CATALOGUE IS STATICALLY LINKED, which is what its manifest row says and why it is spawned
	// the way the boot chain spawns it rather than through the dynamic loader.
	loader::spawn_elf_process(sched::root_domain(), catalogue_elf, catalogue_boot_user, Rights::ALL).expect("spawn FontCatalogue");
	// THE RIGHTS THE SUPERVISOR HANDS, and no wider. The service checks its bootstrap against the
	// generated plan and refuses a role that carries more than its row allows - correctly - so a
	// harness standing in for the supervisor has to stand in accurately.
	send_cap(&catalogue_boot_kernel, b"FONTDIR", fontdir, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("the catalogue's font directory");
	send_cap(&catalogue_boot_kernel, b"ADMIN", admin_server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("the catalogue's admin root");
	send_cap(&catalogue_boot_kernel, b"SERVE", serve_server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("the catalogue's serve root");
	let online = loop {
		storage.pump();
		if let Ok(message) = catalogue_boot_kernel.recv() {
			break message;
		}
	};
	assert_eq!(&online.bytes[..], b"FontCatalogue: online", "the catalogue started over the staged font directory");

	// THE PROGRAM, with its console, its launch context and its ONE capability - in the order its
	// bootstrap reads them, because a bootstrap is positional.
	let (boot_kernel, boot_user) = Channel::create();
	let (console, program_console) = Channel::create();
	let _textconf = spawn_dynamic_test_process(sched::root_domain(), textconf_elf, boot_user);
	send_cap(&boot_kernel, b"STDOUT", program_console, Rights::ALL).expect("the program's console");
	boot_kernel.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	boot_kernel.send(Message::new(launch_context(b"", b"vol://system"), alloc::vec::Vec::new())).expect("the program's launch context");
	// THIS TEST'S OWN CONNECTION to the catalogue, minted before the root is handed on: the watch is checked on it below.
	let watcher = storage.connect_from(&serve_client);
	// TWO CLIENTS AT ONCE, INTERLEAVED. PermissionManager mints each application a connection of its own from this root,
	// because every generated client starts its correlations at the same number and takes exactly the next reply: two
	// applications holding one connection would read each other's answers. Two connections minted the way it mints them,
	// a LIST sent on the first and a RESOLVE-INFO on the second before either is read: each answer arrives on its own
	// connection, and is its own.
	{
		let first = storage.connect_from(&serve_client);
		let second = storage.connect_from(&serve_client);
		let ask = |channel: &Channel, op: u16, corr: u32, body: &[u8]| {
			let mut request = alloc::vec::Vec::new();
			request.extend_from_slice(&op.to_le_bytes());
			request.extend_from_slice(&corr.to_le_bytes());
			request.extend_from_slice(body);
			channel.send(Message::new(request, alloc::vec::Vec::new())).expect("a catalogue request");
		};
		let answer = |storage: &mut StorageHarness, channel: &Channel| -> Message {
			for _ in 0..100_000 {
				storage.pump();
				if let Ok(reply) = channel.recv() {
					return reply;
				}
			}
			panic!("the font catalogue did not answer");
		};
		// THE FACE'S IDENTITY, from a LIST on its own first: its digest's length, the digest, the index.
		ask(&first, 1, 0xf1_0001, &[]);
		let list = answer(&mut storage, &first);
		assert!(le_u32(&list.bytes, 0) == 0xf1_0001 && list.bytes.get(4) == Some(&1) && list.bytes.len() >= 9 && u16::from_le_bytes([list.bytes[5], list.bytes[6]]) >= 1, "the catalogue lists its staged faces");
		let digest_length = usize::from(u16::from_le_bytes([list.bytes[7], list.bytes[8]]));
		let identity = list.bytes[7..9 + digest_length + 4].to_vec();
		ask(&first, 1, 0xf1_0002, &[]);
		ask(&second, 2, 0xf2_0002, &identity);
		let resolved = answer(&mut storage, &second);
		let listed = answer(&mut storage, &first);
		assert_eq!((le_u32(&resolved.bytes, 0), resolved.bytes.get(4).copied()), (0xf2_0002, Some(1)), "the second client's RESOLVE-INFO is answered on its own connection");
		assert_eq!(resolved.bytes.get(5..5 + identity.len()), Some(&identity[..]), "about the face it named");
		assert_eq!((le_u32(&listed.bytes, 0), listed.bytes.get(4).copied()), (0xf1_0002, Some(1)), "the first client's LIST is answered on its own connection");
		assert_eq!(listed.bytes.get(5..), list.bytes.get(5..), "with the same listing");
		crate::serial_println!("  two catalogue clients interleaved a LIST and a RESOLVE-INFO, each answered on its own connection");
	}
	// THE PROGRAM HOLDS WHAT A GRANT GIVES AN APPLICATION: a connection minted fresh from the root, as PermissionManager
	// mints one for every application granted `font-catalogue`, narrowed to the grant's four rights. The root stays here,
	// because the catalogue's serve loop ends when its root closes.
	let granted = storage.connect_from(&serve_client);
	send_cap(&boot_kernel, b"FONT", granted, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("the program's font catalogue");

	// EVERY LINE IT PRINTS, and a bound on the waiting. A run that never answers is a failure with
	// something to show rather than a suite that stops.
	let mut printed: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();
	let mut idle = 0usize;
	while idle < 200_000 {
		storage.pump();
		match console.recv() {
			Ok(message) => {
				idle = 0;
				for line in message.bytes.split(|byte| *byte == b'\n') {
					if line.is_empty() {
						continue;
					}
					printed.push(alloc::string::String::from_utf8_lossy(line).into_owned());
				}
				if printed.iter().any(|line| line.starts_with("textconf: PASSED") || line.starts_with("textconf: FAILED")) {
					break;
				}
			}
			Err(_) => idle += 1,
		}
	}

	// WHAT IT SAID, IN THE RUN'S OWN LOG. The program's console is this channel and not the serial
	// port, so without this the evidence of a passing run exists only inside the assertion that reads
	// it - and a reader looking at a green suite would have no way to see the numbers.
	for line in &printed {
		crate::serial_println!("  {line}");
	}
	let shown = printed.join(" | ");
	assert!(printed.iter().any(|line| line.contains("through the catalogue")), "the program reached its face through the catalogue, and printed: {shown}");
	// BOTH SIZES, AND THE TWO ARE DIFFERENT CHECKS. At the aligned size every pixel is wholly covered
	// or wholly clear and is compared EXACTLY; at the fractional one most of the outline's boundary is
	// partially covered and carries the frozen antialiasing tolerance. A run at one size alone would
	// exercise one of the two rules and report a pass for both.
	assert!(printed.iter().any(|line| line.starts_with("textconf: 50 px:")), "the aligned size was compared, and printed: {shown}");
	assert!(printed.iter().any(|line| line.starts_with("textconf: 37 px:")), "the fractional size was compared, and printed: {shown}");
	// THE SCRIPTS, BY THE TAG EACH CASE WAS SHAPED UNDER - Arabic, Devanagari and Thai - and the
	// paragraph whose two directions meet on one line. Every case shaped is drawn at both of the
	// corpus sizes: the aligned one, where every pixel is compared exactly, and the fractional one.
	assert!(printed.iter().any(|line| line.starts_with("textconf: loaded ") && line.contains("conformance-alpha.ttf")), "the Arabic and Hebrew face was reached through the catalogue, and printed: {shown}");
	assert!(printed.iter().any(|line| line.starts_with("textconf: loaded ") && line.contains("conformance-complex.ttf")), "the Devanagari and Thai face was reached through the catalogue, and printed: {shown}");
	// AND HEBREW, whose marks sit on a base drawn after them - the right-to-left placement.
	for script in ["(arab)", "(dev2)", "(thai)", "(hebr)"] {
		assert!(printed.iter().any(|line| line.starts_with("textconf: shaped '") && line.contains(script) && line.contains("exactly as authored")), "a {script} case was shaped exactly as the corpus declares, and printed: {shown}");
	}
	let shaped = printed.iter().filter(|line| line.starts_with("textconf: shaped '") || line.starts_with("textconf: laid out '")).count();
	let paragraphs = printed.iter().filter(|line| line.starts_with("textconf: laid out '") && line.contains("in the authored order with the authored glyphs")).count();
	assert!(paragraphs >= 1, "the mixed-direction paragraph went through every stage of the pipeline as authored, and printed: {shown}");
	for size in ["200", "50", "37"] {
		let marker = alloc::format!(" at {size} px: ");
		let drawn = printed.iter().filter(|line| line.starts_with("textconf: drawn '") && line.contains(marker.as_str()) && line.ends_with("and a one-pixel shift is refused")).count();
		assert_eq!(drawn, shaped, "every shaped case and paragraph was drawn to the analytic oracle at {size} px, and printed: {shown}");
	}
	// AND THE COMPOSITING RULE WAS EXERCISED: at 37 px some pixel is covered in part by two glyphs, and it
	// was drawn as one over the other - a size that shared none would have asserted the rule over nothing.
	assert!(printed.iter().any(|line| line.starts_with("textconf: drawn '") && line.contains(" at 37 px: ") && !line.contains(", 0 pixel(s) two glyphs share")), "a case drew pixels two glyphs share, and printed: {shown}");
	assert!(printed.iter().any(|line| line.starts_with("textconf: PASSED")), "the corpus rendered to the analytic oracle, and printed: {shown}");

	// THE DIRECTORY IS WATCHED. A face removed behind the catalogue's back - through a writable scope on the same
	// directory, as an installer's would be - is withdrawn without anyone asking for a rescan: LIST stops naming it
	// within a few of the catalogue's one-second looks. Unwatched, it was listed until the service restarted.
	let listed = |storage: &mut StorageHarness, corr: u32| -> Option<u16> {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&1u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		watcher.send(Message::new(request, alloc::vec::Vec::new())).ok()?;
		for _ in 0..100_000 {
			storage.pump();
			if let Ok(reply) = watcher.recv() {
				let answered = le_u32(&reply.bytes, 0) == corr && reply.bytes.get(4) == Some(&1) && reply.bytes.len() >= 7;
				return answered.then(|| u16::from_le_bytes([reply.bytes[5], reply.bytes[6]]));
			}
		}
		None
	};
	let before = listed(&mut storage, 0xf0_0001).filter(|faces| *faces >= 1).expect("the staged faces are listed before one is removed");
	let writable = storage.open_directory_scope(b"vol://system/share/fonts", true);
	let path = b"vol://system/share/fonts/lastresort.ttf";
	let mut remove = alloc::vec::Vec::new();
	remove.extend_from_slice(&4u16.to_le_bytes());
	remove.extend_from_slice(&0xf0_0002u32.to_le_bytes());
	remove.extend_from_slice(&(path.len() as u16).to_le_bytes());
	remove.extend_from_slice(path);
	writable.send(Message::new(remove, alloc::vec::Vec::new())).expect("the remove request");
	let mut removed = None;
	for _ in 0..100_000 {
		storage.pump();
		if let Ok(reply) = writable.recv() {
			removed = Some(reply);
			break;
		}
	}
	assert_eq!(removed.and_then(|reply| reply.bytes.get(4).copied()), Some(1), "the writable scope removed the face");
	let deadline = arch::apic::ticks().saturating_add(1000);
	let mut corr = 0xf0_0010u32;
	let mut withdrawn = false;
	while !withdrawn && arch::apic::ticks() < deadline {
		sched::run_until_idle_until(arch::apic::ticks().saturating_add(10));
		corr += 1;
		withdrawn = listed(&mut storage, corr) == Some(before - 1);
	}
	assert!(withdrawn, "the catalogue withdrew a face removed from its watched directory, with no rescan asked for");
	crate::serial_println!("  the face removed from the watched directory was withdrawn with no rescan asked for");
}

tagged_test!(the_font_catalogue_refuses_a_face_replaced_behind_it_and_keeps_nothing_of_a_client, [Text, Service, Storage], id = "kernel.applications.the_font_catalogue_refuses_a_face_replaced_behind_it_and_keeps_nothing_of_a_client", covers = ["bin.font_catalogue", "bin.lsfont", "services"]);
// THE CATALOGUE'S OWN GATES THAT THE CORPUS RUN ABOVE DOES NOT REACH, on one catalogue in a Domain of its own.
//
// THE `Factory` ROUTE. A service the manifest declares with a `factory` role on the catalogue is handed what the
// supervisor's bootstrap mints for it: CONNECT on the SERVE root end the supervisor keeps, the connection narrowed to a
// client's four rights. An application granted `font-catalogue` is handed what PermissionManager mints: CONNECT on its
// copy of the same root, narrowed to the same four. The corpus run above hands its program the second; `lsfont` here
// holds the first, and lists through it.
//
// A FACE REPLACED BEHIND ITS BACK, WITH THE HINT NEVER DELIVERED. The catalogue's directory is carried through this
// test, which answers its watch with a stream nothing is sent on - the dropped hint, driven by not delivering the event
// at all. The face is replaced after its INFO; RESOLVE-INTO under the identity and generation that INFO answered must
// refuse rather than hand over the replacement's bytes under the old identity, and the next LIST and INFO must name the
// new identity at a new generation. The hint delivered late, after the refusal, then changes nothing.
//
// NOTHING OF A CLIENT IS KEPT. A client that retains N resolved faces carries them in its own Domain while the
// catalogue's stays where it was; the catalogue's handle count is the same after every resolve; every refusal - an
// object too small, a stale generation, a handle of the wrong type or short of `write` - is typed and leaves the
// catalogue's handle table and Domain as they were; and a client that exits gives back every face it held, with the
// catalogue doing nothing.
fn the_font_catalogue_refuses_a_face_replaced_behind_it_and_keeps_nothing_of_a_client() {
	use alloc::sync::Arc;
	use alloc::vec::Vec;
	use object::address_space::AddressSpace;
	use object::channel::{Channel, Message};
	use object::domain::{Domain, UNLIMITED};
	use object::handle::Capability;
	use object::memory_object::MemoryObject;
	use object::process::Process;
	use object::rights::Rights;
	use storage_proto::generated::liber::storage::v1::volume;

	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	const FACE: &[u8] = b"vol://system/share/fonts/replaced.ttf";
	const DECLARATION: &[u8] = b"vol://system/share/fonts/replaced.ttf.face";
	const ALPHA: &[u8] = include_bytes!("../../tests/fonts/conformance-alpha.ttf");
	const ALPHA_DECLARED: &str = include_str!("../../tests/fonts/conformance-alpha.ttf.face");
	const FAMILY: &[u8] = b"LiberSystem Conformance Alpha";
	const RETAINED: usize = 8;

	// THE CATALOGUE'S DIRECTORY, CARRIED THROUGH THIS TEST. Every request passes on to the read-only scope and every answer
	// back, except that a watch is answered with a stream this test holds and sends nothing on; the stream the service
	// opened is kept here, unread, for the late delivery below.
	struct Carrier {
		catalogue: Arc<Channel>,
		scope: Arc<Channel>,
		watches: Vec<u32>,
		silent: Vec<Arc<Channel>>,
		withheld: Vec<Arc<Channel>>,
		passed: usize,
	}

	impl Carrier {
		fn pass(&mut self) {
			while let Ok(mut request) = self.catalogue.recv() {
				if request.bytes.len() >= 6 && le_u16(&request.bytes, 0) == volume::OP_WATCH {
					self.watches.push(le_u32(&request.bytes, 2));
				}
				let (bytes, caps) = (core::mem::take(&mut request.bytes), core::mem::take(&mut request.caps));
				self.scope.send(Message::new(bytes, caps)).expect("the catalogue's request, passed on");
				self.passed += 1;
			}
			while let Ok(mut reply) = self.scope.recv() {
				let (bytes, mut caps) = (core::mem::take(&mut reply.bytes), core::mem::take(&mut reply.caps));
				let corr = if bytes.len() >= 4 { le_u32(&bytes, 0) } else { 0 };
				if let Some(at) = self.watches.iter().position(|watch| *watch == corr) {
					self.watches.remove(at);
					if let Some(stream) = caps.pop() {
						let (consumer, producer) = Channel::create();
						caps.push(Capability::new(consumer, stream.rights()));
						self.silent.push(producer);
						self.withheld.push(stream.object().into_any_arc().downcast::<Channel>().expect("a watch is a stream"));
					}
				}
				self.catalogue.send(Message::new(bytes, caps)).expect("the scope's answer, passed back");
			}
		}

		// What the service sent on the watches it opened, delivered now.
		fn deliver_late(&mut self) -> usize {
			let mut delivered = 0;
			for (real, silent) in self.withheld.iter().zip(self.silent.iter()) {
				while let Ok(mut event) = real.recv() {
					let (bytes, caps) = (core::mem::take(&mut event.bytes), core::mem::take(&mut event.caps));
					silent.send(Message::new(bytes, caps)).expect("a hint, delivered late");
					delivered += 1;
				}
			}
			delivered
		}
	}

	// The machine, one step: the services, the stand-in disk and the directory this test carries.
	fn turn(storage: &mut StorageHarness, carrier: &mut Carrier) {
		storage.pump();
		carrier.pass();
	}

	// One request and its answer, the machine turning while it is waited for.
	fn ask(storage: &mut StorageHarness, carrier: &mut Carrier, connection: &Channel, op: u16, corr: u32, body: &[u8], caps: Vec<Capability>) -> Vec<u8> {
		let mut request = Vec::new();
		request.extend_from_slice(&op.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(body);
		connection.send(Message::new(request, caps)).expect("a catalogue request");
		for _ in 0..100_000 {
			turn(storage, carrier);
			if let Ok(mut reply) = connection.recv() {
				assert_eq!(le_u32(&reply.bytes, 0), corr, "the answer is to the request asked");
				return core::mem::take(&mut reply.bytes);
			}
		}
		panic!("the font catalogue did not answer operation {op}");
	}

	// A connection minted from the root the way both routes mint one: CONNECT, answered with the client end.
	fn mint(storage: &mut StorageHarness, carrier: &mut Carrier, root: &Channel) -> Arc<Channel> {
		root.send(Message::new(abi::CONNECT_OP.to_le_bytes().to_vec(), Vec::new())).expect("a connect request");
		for _ in 0..100_000 {
			turn(storage, carrier);
			if let Ok(reply) = root.recv() {
				let cap = reply.caps.first().expect("the minted connection");
				return cap.object().into_any_arc().downcast::<Channel>().expect("a connection is a channel");
			}
		}
		panic!("the font catalogue did not mint a connection");
	}

	// The faces a LIST names, each as its identity the way the wire carries it (the digest's length, the digest, the
	// index) and its family.
	fn listed(reply: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
		assert_eq!(reply.get(4), Some(&1), "the listing was answered: {reply:?}");
		let length_at = |at: usize| usize::from(le_u16(reply, at));
		let mut faces = Vec::new();
		let mut at = 7;
		for _ in 0..length_at(5) {
			let start = at;
			at += 2 + length_at(at) + 4;
			let identity = reply[start..at].to_vec();
			let family = reply[at + 2..at + 2 + length_at(at)].to_vec();
			at += 2 + length_at(at);
			// The style; the format, weight, width and slant; and the axes, sixteen bytes each.
			at += 2 + length_at(at);
			at += 1 + 2 + 1 + 1;
			at += 2 + length_at(at) * 16;
			faces.push((identity, family));
		}
		faces
	}

	// What RESOLVE-INFO answered: the generation the answer is about, and the face's length.
	fn info(reply: &[u8], identity: &[u8]) -> (u64, u64) {
		assert_eq!(reply.get(4), Some(&1), "RESOLVE-INFO was answered: {reply:?}");
		assert_eq!(reply.get(5..5 + identity.len()), Some(identity), "about the face it named");
		(le_u64(reply, 5 + identity.len()), le_u64(reply, 13 + identity.len()))
	}

	#[derive(Debug, PartialEq)]
	enum Resolved {
		Filled(u64),
		Stale(u64),
		TooSmall(u64),
		Refused(u8),
	}

	// RESOLVE-INTO, the caller's object handed over as `target`.
	fn into(storage: &mut StorageHarness, carrier: &mut Carrier, connection: &Channel, corr: u32, identity: &[u8], generation: u64, target: Capability) -> Resolved {
		let mut body = identity.to_vec();
		body.extend_from_slice(&generation.to_le_bytes());
		body.extend_from_slice(&0u32.to_le_bytes());
		let reply = ask(storage, carrier, connection, 3, corr, &body, alloc::vec![target]);
		match (reply.get(4), reply.get(5)) {
			(Some(1), Some(0)) => Resolved::Filled(le_u64(&reply, 6)),
			(Some(1), Some(1)) => Resolved::Stale(le_u64(&reply, 6)),
			(Some(1), Some(2)) => Resolved::TooSmall(le_u64(&reply, 6)),
			(Some(0), Some(error)) => Resolved::Refused(*error),
			_ => panic!("RESOLVE-INTO answered something it has no answer for: {reply:?}"),
		}
	}

	let (volume_bytes, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let catalogue_elf = program_elf(&package, volume_bytes, b"font_catalogue").expect("font_catalogue in the package or volume");
	let lsfont_elf = program_elf(&package, volume_bytes, b"lsfont").expect("lsfont in the package or volume");
	let mut storage = StorageHarness::start_system(storage_elf, b"BLOCK", volume_bytes, SYSTEM_CAPACITY);
	assert!(storage.write(FACE, ALPHA, 0xf4_0001), "the face was installed");
	assert!(storage.write(DECLARATION, ALPHA_DECLARED.as_bytes(), 0xf4_0002), "with its declaration");

	// THE REPLACEMENT: the same face declared again over new bytes, as an update installs it - the alpha face padded to
	// 256 KiB, and its declaration naming the new digest. The catalogue parses no face, so what the bytes are is the
	// declaration's business and the digest's. THE SIZE IS FOR THE RETAINED FACES BELOW: eight copies are two megabytes,
	// more than a catalogue keeping them could hide in the heap region it already holds, so its Domain would show them.
	let mut newer = ALPHA.to_vec();
	newer.resize(256 * 1024, 0);
	let newer_digest = bootproto::sha256::digest(&newer);
	let mut newer_declared = alloc::string::String::new();
	for line in ALPHA_DECLARED.lines() {
		if line.starts_with("digest = ") {
			newer_declared.push_str("digest = ");
			for byte in newer_digest.iter() {
				newer_declared.push_str(&alloc::format!("{byte:02x}"));
			}
		} else {
			newer_declared.push_str(line);
		}
		newer_declared.push('\n');
	}

	// THE CATALOGUE, in a Domain of its own so what it holds can be read apart from everything else, its directory carried
	// through this test, and the rights the supervisor hands it.
	let catalogue_domain = Domain::new_child(&sched::root_domain(), UNLIMITED, UNLIMITED, UNLIMITED).expect("the catalogue's Domain");
	let scope = storage.open_directory_scope(b"vol://system/share/fonts", false);
	let (fontdir, carried) = Channel::create();
	let mut carrier = Carrier { catalogue: carried, scope, watches: Vec::new(), silent: Vec::new(), withheld: Vec::new(), passed: 0 };
	let (boot_kernel, boot_user) = Channel::create();
	let (admin_server, _admin_client) = Channel::create();
	let (serve_server, root) = Channel::create();
	let catalogue = loader::spawn_elf_process(catalogue_domain.clone(), catalogue_elf, boot_user, Rights::ALL).expect("spawn FontCatalogue");
	let client_rights = Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER;
	send_cap(&boot_kernel, b"FONTDIR", fontdir, client_rights).expect("the catalogue's font directory");
	send_cap(&boot_kernel, b"ADMIN", admin_server, client_rights).expect("the catalogue's admin root");
	send_cap(&boot_kernel, b"SERVE", serve_server, client_rights).expect("the catalogue's serve root");
	let mut online = None;
	for _ in 0..100_000 {
		turn(&mut storage, &mut carrier);
		if let Ok(message) = boot_kernel.recv() {
			online = Some(message.bytes.clone());
			break;
		}
	}
	assert_eq!(online.as_deref(), Some(&b"FontCatalogue: online"[..]), "the catalogue started over the carried directory");
	assert_eq!(carrier.silent.len(), 1, "and opened its watch through it, on a stream nothing is delivered on");

	// 1. THE `Factory` ROUTE, consumed by a program holding exactly what the supervisor hands a role of that kind.
	let factory = mint(&mut storage, &mut carrier, &root);
	let (lsfont_boot, lsfont_user) = Channel::create();
	let (console, lsfont_console) = Channel::create();
	let lsfont = spawn_dynamic_test_process(sched::root_domain(), lsfont_elf, lsfont_user);
	send_cap(&lsfont_boot, b"STDOUT", lsfont_console, Rights::ALL).expect("lsfont's console");
	lsfont_boot.send(Message::new(b"READY".to_vec(), Vec::new())).expect("endpoint run terminator");
	lsfont_boot.send(Message::new(launch_context(b"", b"vol://system"), Vec::new())).expect("lsfont's launch context");
	send_cap(&lsfont_boot, b"FONT", factory, client_rights).expect("lsfont's catalogue, minted as a Factory role's is");
	lsfont_boot.send(Message::new(b"FONTADMIN".to_vec(), Vec::new())).expect("and no operator path");
	let mut printed: Vec<u8> = Vec::new();
	for _ in 0..200_000 {
		turn(&mut storage, &mut carrier);
		while let Ok(message) = console.recv() {
			printed.extend_from_slice(&message.bytes);
		}
		if lsfont.is_terminated() {
			break;
		}
	}
	while let Ok(message) = console.recv() {
		printed.extend_from_slice(&message.bytes);
	}
	let shown = alloc::string::String::from_utf8_lossy(&printed).into_owned();
	assert!(lsfont.is_terminated(), "lsfont listed and left: {shown}");
	assert!(printed.split(|byte| *byte == b'\n').any(|line| line.starts_with(FAMILY)), "and named the installed face, which it reached through the Factory route: {shown}");
	crate::serial_println!("  lsfont listed the installed faces through a connection minted as a Factory role's is");

	// 2. A FACE REPLACED AFTER ITS INFO, AND THE HINT NEVER DELIVERED.
	let client = mint(&mut storage, &mut carrier, &root);
	let faces = listed(&ask(&mut storage, &mut carrier, &client, 1, 0xf4_0010, &[], Vec::new()));
	let alpha = faces.iter().find(|(_, family)| family.as_slice() == FAMILY).map(|(identity, _)| identity.clone()).expect("the installed face is listed");
	let (generation, length) = info(&ask(&mut storage, &mut carrier, &client, 2, 0xf4_0011, &alpha, Vec::new()), &alpha);
	assert_eq!(length, ALPHA.len() as u64, "INFO answered the installed face's length");
	assert!(storage.write(FACE, &newer, 0xf4_0012), "the face was replaced");
	assert!(storage.write(DECLARATION, newer_declared.as_bytes(), 0xf4_0013), "with a declaration naming the new bytes");
	// MARKED, so that "nothing was written" is about this call and not about what the frames held before.
	let object = MemoryObject::create(newer.len()).expect("the caller's object");
	crate::copy_into_object(&object, &alloc::vec![0x5a; newer.len()]);
	let answer = into(&mut storage, &mut carrier, &client, 0xf4_0014, &alpha, generation, Capability::new(object.clone(), Rights::MAP | Rights::WRITE));
	let Resolved::Stale(current) = answer else { panic!("RESOLVE-INTO under the old identity answered {answer:?} rather than refusing it") };
	assert!(current > generation, "the refusal names a new generation: {current} after {generation}");
	assert!(read_from_object(&object, newer.len()).iter().all(|byte| *byte == 0x5a), "and nothing was written into the caller's object");
	let faces = listed(&ask(&mut storage, &mut carrier, &client, 1, 0xf4_0015, &[], Vec::new()));
	assert!(!faces.iter().any(|(identity, _)| *identity == alpha), "the old identity is no longer listed");
	let replaced = faces.iter().find(|(_, family)| family.as_slice() == FAMILY).map(|(identity, _)| identity.clone()).expect("the replaced face is listed");
	assert_eq!(replaced.get(2..2 + newer_digest.len()), Some(&newer_digest[..]), "under the identity of the bytes that replaced it");
	let (now, now_length) = info(&ask(&mut storage, &mut carrier, &client, 2, 0xf4_0016, &replaced, Vec::new()), &replaced);
	assert_eq!((now, now_length), (current, newer.len() as u64), "and INFO answers it at the generation the refusal named");
	crate::serial_println!("  a face replaced with its hint withheld was refused under its old identity, generation {generation} -> {now}");
	// AND THE HINT, DELIVERED LATE, CHANGES NOTHING: the catalogue reads the directory again and finds it as the refusal
	// left it.
	let reads = carrier.passed;
	let late = carrier.deliver_late();
	assert!(late >= 1, "the service did send a hint, which this test withheld until now");
	let deadline = arch::apic::ticks().saturating_add(500);
	while carrier.passed == reads && arch::apic::ticks() < deadline {
		sched::run_until_idle_until(arch::apic::ticks().saturating_add(10));
		turn(&mut storage, &mut carrier);
	}
	assert!(carrier.passed > reads, "the catalogue acted on the late hint and read its directory again");
	let (after, _) = info(&ask(&mut storage, &mut carrier, &client, 2, 0xf4_0017, &replaced, Vec::new()), &replaced);
	assert_eq!(after, now, "and the generation did not move: the replacement was published when the refusal was made");

	// 3. NOTHING OF A CLIENT IS KEPT. The client is a process in a Domain of its own, holding every object it is handed.
	let client_domain = Domain::new_child(&sched::root_domain(), UNLIMITED, UNLIMITED, UNLIMITED).expect("the client's Domain");
	let holder = Process::new(AddressSpace::create_in(&client_domain).expect("the client's address space"), client_domain.clone()).expect("the client");
	// ONE RESOLVE FIRST, so the catalogue has read and handed over a face once before anything is measured.
	let warm = MemoryObject::create(newer.len()).expect("a first object");
	assert_eq!(into(&mut storage, &mut carrier, &client, 0xf4_0020, &replaced, now, Capability::new(warm.clone(), Rights::MAP | Rights::WRITE)), Resolved::Filled(newer.len() as u64), "a first resolve");
	drop(warm);
	let handles = catalogue.handle_count();
	let held = catalogue_domain.account().memory().used();
	let carried_before = client_domain.account().memory().used();
	for n in 0..RETAINED {
		let object = MemoryObject::create_in(&client_domain, newer.len()).ok().expect("the client's object");
		holder.install(object.clone(), Rights::READ | Rights::WRITE | Rights::MAP | Rights::TRANSFER).expect("held by the client");
		let answer = into(&mut storage, &mut carrier, &client, 0xf4_0030 + n as u32, &replaced, now, Capability::new(object.clone(), Rights::MAP | Rights::WRITE));
		assert_eq!(answer, Resolved::Filled(newer.len() as u64), "resolve {n} filled the client's object");
		assert!(read_from_object(&object, newer.len()) == newer, "with the face's bytes (resolve {n})");
		// THE DOMAIN FIRST: a copy kept in the catalogue's own memory grows its heap by a mapped region, which is a handle
		// too, and is reported here as what it is.
		assert_eq!(catalogue_domain.account().memory().used(), held, "and the catalogue's Domain carries nothing of it (resolve {n})");
		assert_eq!(catalogue.handle_count(), handles, "and the catalogue holds no handle more than it did: no client object kept across the reply (resolve {n})");
	}
	let page = crate::mem::frame::PAGE_SIZE;
	let face_charge = (newer.len() as u64).div_ceil(page) * page;
	assert_eq!(client_domain.account().memory().used(), carried_before + RETAINED as u64 * face_charge, "the client's Domain carries the {RETAINED} faces it retains");
	assert_eq!(catalogue_domain.account().memory().used(), held, "and the catalogue's Domain carries none of them");
	// EVERY REFUSAL IS TYPED, and none is a fallback to the catalogue's own memory.
	{
		let small = MemoryObject::create_in(&client_domain, newer.len() - 4096).ok().expect("an object a page too small");
		crate::copy_into_object(&small, &alloc::vec![0x5a; newer.len() - 4096]);
		assert_eq!(into(&mut storage, &mut carrier, &client, 0xf4_0040, &replaced, now, Capability::new(small.clone(), Rights::MAP | Rights::WRITE)), Resolved::TooSmall(newer.len() as u64), "an object too small is refused with the length the face needs");
		assert!(read_from_object(&small, newer.len() - 4096).iter().all(|byte| *byte == 0x5a), "and is left as it was");
		let object = MemoryObject::create_in(&client_domain, newer.len()).ok().expect("the client's object");
		crate::copy_into_object(&object, &alloc::vec![0x5a; newer.len()]);
		assert_eq!(into(&mut storage, &mut carrier, &client, 0xf4_0041, &replaced, now + 1, Capability::new(object.clone(), Rights::MAP | Rights::WRITE)), Resolved::Stale(now), "a generation that is not current is refused with the current one");
		let (wrong, _peer) = Channel::create();
		assert_eq!(into(&mut storage, &mut carrier, &client, 0xf4_0042, &replaced, now, Capability::new(wrong, Rights::ALL)), Resolved::Refused(0), "a handle that is not a memory object is refused as denied");
		assert_eq!(into(&mut storage, &mut carrier, &client, 0xf4_0043, &replaced, now, Capability::new(object.clone(), Rights::MAP | Rights::READ)), Resolved::Refused(0), "and so is one without `write`");
		assert!(read_from_object(&object, newer.len()).iter().all(|byte| *byte == 0x5a), "and nothing was written into the objects the refusals were handed");
	}
	assert_eq!(catalogue.handle_count(), handles, "every refusal left the catalogue's handle table as it was");
	assert_eq!(catalogue_domain.account().memory().used(), held, "and its Domain");
	// THE CLIENT EXITS, and every face it held goes with it - with the catalogue doing nothing.
	holder.terminate();
	assert_eq!(client_domain.account().memory().used(), carried_before, "the client's exit gave back every face it held");
	assert_eq!(catalogue.handle_count(), handles, "with the catalogue's handle table untouched");
	assert_eq!(catalogue_domain.account().memory().used(), held, "and its Domain");
	crate::serial_println!("  {RETAINED} retained faces were the client's {} bytes and none of the catalogue's; four refusals typed; the exit gave them back", RETAINED as u64 * face_charge);
}

tagged_test!(the_2d_profile_conforms_on_the_target, [Image, Process, Slow], id = "kernel.applications.the_2d_profile_conforms_on_the_target", covers = ["bin.test2d-conformance-sw", "render2d", "soft2d", "kernel"]);
// `Render2D Core Profile 1`, WALKED ENTRY BY ENTRY WHERE THE ARITHMETIC ACTUALLY RUNS.
//
// THE HOST TESTS OF THE SAME SCENES ARE NOT THIS CLAIM. A host test runs on the machine that built
// the image, once, with that machine's floating point; what "the profile is implemented on all three
// architectures" is about is the same rasteriser running on the target. The suite is a library for
// exactly this reason, and this runs the staged program that is a few lines around it.
//
// IT HOLDS NOTHING. No display, no input, no volume, no font catalogue: every scene draws into
// memory it allocated itself and reads the pixels back, so a failure here is about the profile and
// not about a service that happened to be running - which is also why this test is twenty lines
// where the text one is a hundred.
//
// AND IT FAILS ON `Unsupported` AS WELL AS ON A WRONG PICTURE. The profile is a CLOSED list: a
// backend that refuses a Profile 1 drawing is not a backend with a gap, it is a backend that does not
// conform, and the program reports the two apart so a reader can tell "this is wrong" from "this is
// missing".
fn the_2d_profile_conforms_on_the_target() {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	let (volume, package) = scenario_packages().expect("scenario packages");
	let suite_elf = program_elf(&package, volume, b"test2d-conformance-sw").expect("test2d-conformance-sw in the package or volume");

	let (boot_kernel, boot_user) = Channel::create();
	let (console, program_console) = Channel::create();
	let _suite = spawn_dynamic_test_process(sched::root_domain(), suite_elf, boot_user);
	send_cap(&boot_kernel, b"STDOUT", program_console, Rights::ALL).expect("the suite's console");
	boot_kernel.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	boot_kernel.send(Message::new(launch_context(b"", b"vol://system"), alloc::vec::Vec::new())).expect("the suite's launch context");

	// EVERY LINE IT PRINTS, and a bound on the waiting. A run that never answers is a failure with
	// something to show rather than a suite that stops.
	let mut printed: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();
	let mut idle = 0usize;
	while idle < 4_000 {
		// THE SUITE HAS TO BE GIVEN THE PROCESSOR. Nothing else here is pumping a service, so a loop
		// that only polled its end of the channel would spin at the same priority as the program it
		// is waiting for and read an empty channel for ever.
		sched::run_until_idle();
		match console.recv() {
			Ok(message) => {
				idle = 0;
				for line in message.bytes.split(|byte| *byte == b'\n') {
					if line.is_empty() {
						continue;
					}
					printed.push(alloc::string::String::from_utf8_lossy(line).into_owned());
				}
				if printed.iter().any(|line| line.contains("conforms") || line.contains("DOES NOT CONFORM")) {
					break;
				}
			}
			Err(_) => idle += 1,
		}
	}

	// THE FAILURES, IN THE RUN'S OWN LOG, one line each and named by feature - which is the whole
	// difference between this and a screenshot comparison: a reader sees WHICH entry of the profile
	// is not implemented rather than that something changed.
	for line in printed.iter().filter(|line| !line.starts_with("test2d-conformance: pass ")) {
		crate::serial_println!("  {line}");
	}
	let shown: alloc::string::String = printed.iter().filter(|line| !line.starts_with("test2d-conformance: pass ")).cloned().collect::<alloc::vec::Vec<_>>().join(" | ");
	let passes = printed.iter().filter(|line| line.starts_with("test2d-conformance: pass ")).count();
	assert!(printed.iter().any(|line| line.starts_with("test2d-conformance: start")), "the suite started, and printed: {shown}");
	assert!(passes > 100, "every feature of the profile has a scene and each one printed its own line: {passes} passed, {shown}");
	// THE COUNT THE PROGRAM ITSELF KEEPS, including the features with no scene at all - without that
	// last number a feature added to the profile is a feature nobody tests and the run still passes.
	assert!(printed.iter().any(|line| line.contains("0 failed, 0 unsupported, 0 untested")), "nothing failed, nothing was refused and nothing is untested: {shown}");
	assert!(printed.iter().any(|line| line == "test2d-conformance: conforms"), "the run conforms, and printed: {shown}");
}

tagged_test!(the_3d_profiles_conform_on_the_target, [Image, Process, Slow], id = "kernel.applications.the_3d_profiles_conform_on_the_target", covers = ["bin.test3d-conformance-sw", "render3d", "scene3d", "soft3d", "render-shader", "render-math", "kernel"]);
// Core is a separate executable phase: it neither executes nor waits for Extended.
fn the_3d_profiles_conform_on_the_target() {
	let printed = run_3d_conformance_phase(b"--core", false);
	let shown = printed.join(" | ");
	assert!(printed.iter().any(|line| line == "test3d-conformance: start core"), "{shown}");
	assert_eq!(printed.iter().filter(|line| line.starts_with("test3d-conformance: pass ")).count(), 160, "every entry of the two frozen Core profiles: {shown}");
	assert!(printed.iter().any(|line| line.starts_with("test3d-conformance: render3d ") && line.contains("0 failed, 0 unsupported, 0 untested")), "Render3D Core: {shown}");
	assert!(printed.iter().any(|line| line.starts_with("test3d-conformance: scene3d ") && line.contains("0 failed, 0 unsupported, 0 untested")), "Scene3D Core: {shown}");
	assert!(printed.iter().any(|line| line == "test3d-conformance: conforms"), "{shown}");
	assert!(!printed.iter().any(|line| line.starts_with("test3d-conformance: scene3d-extended ") || line.contains("Scene3D Extended Profile 1")), "Core did not request or claim Extended: {shown}");
}

tagged_test!(the_3d_extended_profile_conforms_on_the_target, [Image, Process, Slow], id = "kernel.applications.the_3d_extended_profile_conforms_on_the_target", covers = ["bin.test3d-conformance-sw", "scene3d", "soft3d", "render-shader", "render-math", "kernel"]);
// Extended is claimed entirely on each architecture, with its own key and result.
fn the_3d_extended_profile_conforms_on_the_target() {
	let printed = run_3d_conformance_phase(b"--extended", true);
	let shown = printed.join(" | ");
	assert!(printed.iter().any(|line| line == "test3d-conformance: start extended"), "{shown}");
	assert_eq!(printed.iter().filter(|line| line.starts_with("test3d-conformance: pass ")).count(), 62, "every entry of the frozen Extended profile: {shown}");
	assert!(printed.iter().any(|line| line.starts_with("test3d-conformance: scene3d-extended ") && line.contains("0 failed, 0 unsupported, 0 untested")), "Scene3D Extended: {shown}");
	assert!(printed.iter().any(|line| line == "test3d-conformance: carries Scene3D Extended Profile 1"), "{shown}");
	assert!(!printed.iter().any(|line| line.starts_with("test3d-conformance: render3d ") || line.starts_with("test3d-conformance: scene3d ") || line == "test3d-conformance: conforms"), "Extended did not run or claim Core: {shown}");
}

fn run_3d_conformance_phase(arguments: &[u8], extended: bool) -> alloc::vec::Vec<alloc::string::String> {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	let (volume, package) = scenario_packages().expect("scenario packages");
	let suite_elf = program_elf(&package, volume, b"test3d-conformance-sw").expect("test3d-conformance-sw in the package or volume");

	let (boot_kernel, boot_user) = Channel::create();
	let (console, program_console) = Channel::create();
	let _suite = spawn_dynamic_test_process(sched::root_domain(), suite_elf, boot_user);
	send_cap(&boot_kernel, b"STDOUT", program_console, Rights::ALL).expect("the suite's console");
	boot_kernel.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	boot_kernel.send(Message::new(launch_context(arguments, b"vol://system"), alloc::vec::Vec::new())).expect("the suite's launch context");

	// EVERY LINE IT PRINTS, and a bound on the waiting. A run that never answers is a failure with
	// something to show rather than a suite that stops.
	let mut printed: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();
	let mut idle = 0usize;
	while idle < 4_000 {
		// THE SUITE HAS TO BE GIVEN THE PROCESSOR. Nothing else here is pumping a service, so a loop
		// that only polled its end of the channel would spin at the same priority as the program it
		// is waiting for and read an empty channel for ever.
		sched::run_until_idle();
		match console.recv() {
			Ok(message) => {
				idle = 0;
				for line in message.bytes.split(|byte| *byte == b'\n') {
					if line.is_empty() {
						continue;
					}
					printed.push(alloc::string::String::from_utf8_lossy(line).into_owned());
				}
				// Each phase has its own terminal verdict; Core never waits for Extended.
				if printed.iter().any(|line| if extended { line.contains("Scene3D Extended Profile 1") } else { line == "test3d-conformance: conforms" || line == "test3d-conformance: DOES NOT CONFORM" }) {
					break;
				}
			}
			Err(_) => idle += 1,
		}
	}

	for line in printed.iter().filter(|line| !line.starts_with("test3d-conformance: pass ")) {
		crate::serial_println!("  {line}");
	}
	printed
}

tagged_test!(the_3d_demo_renders_a_lit_scene_and_survives_a_resize, [Display, Input, Process, Service, Image], id = "kernel.applications.the_3d_demo_renders_a_lit_scene_and_survives_a_resize", covers = ["bin.test3d-sw", "scene3d", "render3d", "soft3d", "render-shader", "render-math", "graphics-app", "surface"]);
fn the_3d_demo_renders_a_lit_scene_and_survives_a_resize() {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	// A SMALL SCENE, BECAUSE THIS IS A CPU RASTERISER AND THIS IS A KERNEL TEST. Every fragment is a
	// shader run, so the extent decides how long the test takes; sixty-four by forty-eight is three
	// thousand fragments a frame, which is enough for a cube, a ground plane and a panel to overlap
	// and few enough to run a dozen frames inside a bounded scheduler loop.
	const WIDTH: u32 = 64;
	const HEIGHT: u32 = 48;

	let (volume, package) = scenario_packages().expect("scenario packages");
	let demo_elf = program_elf(&package, volume, b"test3d-sw").expect("test3d-sw in the package or volume");

	// FIRST, THE DENIED CAPABILITY. A program that is handed no display must say so and leave, and a
	// program that BLOCKED on a capability nobody is going to send would hang a launcher instead -
	// which is a failure with no output at all, because it happens before the first line it prints.
	{
		let (bootstrap, child) = Channel::create();
		let (stdout, child_stdout) = Channel::create();
		let denied = spawn_dynamic_test_process(sched::root_domain(), demo_elf, child);
		send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("the demo's console");
		bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
		bootstrap.send(Message::new(launch_context(b"--no-input", b"vol://system"), alloc::vec::Vec::new())).expect("the demo's launch context");
		// THE TAG WITH NO CAPABILITY ON IT, which is what a launch that was refused the grant sends.
		bootstrap.send(Message::new(b"DISPLAY".to_vec(), alloc::vec::Vec::new())).expect("an empty display grant");
		let mut said: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
		for _ in 0..40_000u32 {
			sched::run_until_idle_until(arch::apic::ticks().saturating_add(1));
			while let Ok(message) = stdout.recv() {
				said.extend_from_slice(&message.bytes);
			}
			if denied.is_terminated() {
				break;
			}
		}
		assert!(denied.is_terminated(), "a demo with no display leaves rather than waiting for one: {said:?}");
		assert!(said.windows(21).any(|window| window == b"test3d-sw: no display"), "and says which capability it was refused: {said:?}");
	}

	let (bootstrap, child) = Channel::create();
	let (stdout, child_stdout) = Channel::create();
	let (display, display_client) = Channel::create();
	let (input, input_client) = Channel::create();
	let process = spawn_dynamic_test_process(sched::root_domain(), demo_elf, child);
	send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("the demo's console");
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	// NO FRAME LIMIT: this run ends on a KEY, which is the half a frame count cannot test.
	//
	// AND THE SCENE IS THE ANIMATED ONE AND NOT A FIXED POSE. What this test reads is that successive
	// frames DIFFER, which is the whole of "it is animated"; `--pose` exists for the pixel checks
	// that need a stated rotation, and using it here would make the two frames identical by
	// construction and the assertion meaningless.
	bootstrap.send(Message::new(launch_context(b"--width 64 --height 48", b"vol://system"), alloc::vec::Vec::new())).expect("the demo's launch context");
	send_cap(&bootstrap, b"DISPLAY", display_client, Rights::ALL).expect("the demo's display");
	send_cap(&bootstrap, b"INPUT_KEYS", input_client, Rights::ALL).expect("the demo's keyboard");

	let mut host = SurfaceHost::new(display, WIDTH, HEIGHT);
	let mut output: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	let mut keys: Option<alloc::sync::Arc<Channel>> = None;
	let mut subscribed = false;
	// THE FRAMES THIS TEST READS, as bytes, sampled at the moment each present is accepted. Two of
	// them at different animation steps is what "multiple DISTINCT presents" means: a demo that
	// presented the same picture forever would satisfy a present counter and nothing else.
	let mut first_frame: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	let mut later_frame: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	let mut presents_before_resize = 0usize;
	let mut resized = false;
	let mut asked_to_leave = false;
	let mut closed = false;
	for _ in 0..400_000u32 {
		sched::run_until_idle_until(arch::apic::ticks().saturating_add(1));
		let call = host.poll();
		closed |= call == Some(HostCall::Closed);
		if call == Some(HostCall::Presented) {
			if first_frame.is_empty() {
				first_frame = read_from_object(&host.image(0), (WIDTH * HEIGHT * 4) as usize);
			} else if later_frame.is_empty() && host.presents >= 3 {
				later_frame = read_from_object(&host.image(0), (WIDTH * HEIGHT * 4) as usize);
			}
		}
		while let Ok(message) = stdout.recv() {
			output.extend_from_slice(&message.bytes);
		}
		// THE INPUT SERVICE'S HALF, STOOD IN FOR HERE. The demo subscribes with the one-shot focus
		// proof its surface minted; what comes back is a stream, and key events arrive on it.
		if !subscribed && let Ok(subscribe) = input.recv() {
			assert_eq!(le_u16(&subscribe.bytes, 0), 2, "the demo subscribes to keys");
			let (service_side, consumer) = Channel::create();
			send_cap(&input, &le_u32(&subscribe.bytes, 2).to_le_bytes(), consumer, Rights::ALL).expect("the demo's key stream");
			keys = Some(service_side);
			subscribed = true;
		}
		// MOVE THE SURFACE UNDER IT ONCE IT HAS DRAWN. A changed extent is a new generation: every
		// image is stale, the scene's own attachments are the wrong size, and what this checks is
		// that the demo rebuilds BOTH and keeps drawing - with the camera and the animation where
		// they were, which is what its report's frame count says. AND IT MOVES WHILE A FRAME IS
		// ACQUIRED, between the acquire and its present: that frame is presented for the generation
		// it was drawn for and refused, which is the window a live resize can land in - the demo
		// used to leave on that refusal - and the demo has to go on to the rebuild.
		if !resized && host.presents >= 4 && !later_frame.is_empty() && host.acquired.is_some() {
			presents_before_resize = host.presents;
			host.reconfigure(WIDTH + 32, HEIGHT + 16);
			resized = true;
		}
		// AND THEN ASK IT TO LEAVE, THROUGH THE KEY A PERSON PRESSES. `q` is one of the three exits
		// the demo has and the only one that travels the focus capability end to end.
		if resized
			&& !asked_to_leave
			&& host.presents >= presents_before_resize + 3
			&& let Some(stream) = keys.as_ref()
		{
			// A frame is the sequence number, the usage and whether it went down. `0x14` is `q`.
			stream.send(Message::new(alloc::vec![0, 0, 0, 0, 0x14, 0, 1], alloc::vec::Vec::new())).expect("the demo's quit key");
			asked_to_leave = true;
		}
		if process.is_terminated() {
			break;
		}
	}
	while let Ok(message) = stdout.recv() {
		output.extend_from_slice(&message.bytes);
	}
	for line in output.split(|byte| *byte == b'\n') {
		if !line.is_empty() {
			crate::serial_println!("  {}", alloc::string::String::from_utf8_lossy(line));
		}
	}
	let contains = |needle: &[u8]| output.windows(needle.len()).any(|window| window == needle);

	assert!(contains(b"test3d-sw: open"), "the demo opened its surface: {output:?}");
	assert!(contains(b"test3d-sw: core passes recorded by scene3d"), "the displayed core passes came through the retained scene and command model: {output:?}");
	assert!(host.presents >= 6, "and presented repeatedly: {} present(s), {output:?}", host.presents);
	// A SCENE AND NOT A CLEAR. The background is dark and the cube, the ground and the panel are not,
	// so a frame with only one distinct colour in it is a frame nothing was drawn into.
	let mut distinct = alloc::vec::Vec::new();
	for pixel in first_frame.chunks_exact(4) {
		if !distinct.iter().any(|seen| seen == &pixel) {
			distinct.push(pixel);
		}
		if distinct.len() > 8 {
			break;
		}
	}
	assert!(distinct.len() > 8, "the first frame is a rendered scene rather than a cleared surface: {} distinct colour(s)", distinct.len());
	// AND THE FRAMES DIFFER, which is the animation. The two were sampled at different steps of the
	// same run, so a demo that drew once and presented the same bytes again would fail here.
	assert!(!later_frame.is_empty(), "a later frame was sampled: {} present(s)", host.presents);
	assert_ne!(first_frame, later_frame, "successive frames differ, so the scene is animated rather than drawn once");
	// THE RESIZE, WHICH THE DEMO'S OWN REPORT COUNTS. A rebuild recreates the two prepared plans, the
	// three attachments and the shared image; the camera and the spin are not in any of them.
	assert!(resized, "the surface was moved under the demo");
	assert_eq!(host.refused, 1, "the frame it had acquired was presented for the old configuration and refused: {output:?}");
	assert!(contains(b"test3d-sw: 1 present(s) refused for a configuration that had moved, and the loop went on"), "and the demo said so and went on: {output:?}");
	assert!(contains(b"rebuilt=1"), "and the demo rebuilt for it exactly once: {output:?}");
	// THE KEY, AND THE EXIT IT CAUSES. The stream came through the focus proof the surface minted,
	// so this is the whole path and not a flag the demo set itself.
	assert!(asked_to_leave, "the demo was asked to leave with a key");
	assert!(process.is_terminated(), "and it left: {output:?}");
	assert!(closed, "the demo explicitly closed its queue before exiting: {output:?}");

	assert!(contains(b"test3d-sw: presented "), "reporting what it had drawn: {output:?}");
}

tagged_test!(the_3d_demo_draws_the_extended_scene_with_a_cast_shadow, [Display, Process, Service, Image], id = "kernel.applications.the_3d_demo_draws_the_extended_scene_with_a_cast_shadow", covers = ["bin.test3d-sw", "render3d", "soft3d", "render-shader", "render-math", "graphics-app", "surface"]);
// `Scene3D Extended Profile 1`'s OWN DEMO PHASE, and it is a phase and not an addition: `--extended`
// draws a physically based sphere with a tangent-space normal map and a cast shadow INSTEAD OF the
// core scene, so every core check above is about a picture this part cannot change.
//
// WHAT IT READS IS THE SHADOW, in two places that fail for different reasons. The demo reports how
// many of the light's map held a caster, which is zero when the light points away from the scene,
// when its projection does not contain the object and when the pass never ran - three failures that
// all produce a picture with no shadow in it. And the GROUND is read out of the frame: it is one
// flat quad of one material under one directional light, so the only thing that can darken part of
// it is something standing between it and the light.
fn the_3d_demo_draws_the_extended_scene_with_a_cast_shadow() {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	const WIDTH: u32 = 64;
	const HEIGHT: u32 = 48;
	// THE BOTTOM OF THE FRAME IS GROUND AND NOTHING ELSE. The sphere stands above the ground plane
	// and the camera looks slightly down at it, so the last rows are the ground in front of it -
	// which is where its shadow falls and where the background cannot reach.
	const GROUND_ROWS: u32 = 6;

	let (volume, package) = scenario_packages().expect("scenario packages");
	let demo_elf = program_elf(&package, volume, b"test3d-sw").expect("test3d-sw in the package or volume");

	let (bootstrap, child) = Channel::create();
	let (stdout, child_stdout) = Channel::create();
	let (display, display_client) = Channel::create();
	let process = spawn_dynamic_test_process(sched::root_domain(), demo_elf, child);
	send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("the demo's console");
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	// FIXED, AND A FRAME COUNT. This phase has nothing to animate - the sphere does not spin, because
	// what it is here to show is a map and a shadow rather than a rotation - so the run ends on a
	// count rather than on a key, and takes no input service at all.
	bootstrap.send(Message::new(launch_context(b"--extended --fixed --frames 3 --no-input --width 64 --height 48", b"vol://system"), alloc::vec::Vec::new())).expect("the demo's launch context");
	send_cap(&bootstrap, b"DISPLAY", display_client, Rights::ALL).expect("the demo's display");

	let mut host = SurfaceHost::new(display, WIDTH, HEIGHT);
	let mut output: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	let mut frame: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for _ in 0..400_000u32 {
		sched::run_until_idle_until(arch::apic::ticks().saturating_add(1));
		if host.poll() == Some(HostCall::Presented) && frame.is_empty() {
			frame = read_from_object(&host.image(0), (WIDTH * HEIGHT * 4) as usize);
		}
		while let Ok(message) = stdout.recv() {
			output.extend_from_slice(&message.bytes);
		}
		if process.is_terminated() {
			break;
		}
	}
	while let Ok(message) = stdout.recv() {
		output.extend_from_slice(&message.bytes);
	}
	for line in output.split(|byte| *byte == b'\n') {
		if !line.is_empty() {
			crate::serial_println!("  {}", alloc::string::String::from_utf8_lossy(line));
		}
	}
	let contains = |needle: &[u8]| output.windows(needle.len()).any(|window| window == needle);

	assert!(contains(b"test3d-sw: open"), "the Extended phase opened its surface: {output:?}");
	assert!(host.presents >= 1, "and presented: {} present(s), {output:?}", host.presents);
	assert!(!frame.is_empty(), "a frame was sampled");

	// THE LIGHT SAW THE CASTER. The line carries the count, so this reads the number rather than the
	// fact that a line was printed: a map of nothing is exactly what a pass pointed the wrong way
	// writes, and it prints the same line.
	let marker = b"test3d-sw: shadow map holds ";
	let at = output.windows(marker.len()).position(|window| window == marker).expect("the shadow map's coverage is reported");
	let digits: alloc::vec::Vec<u8> = output[at + marker.len()..].iter().copied().take_while(|byte| byte.is_ascii_digit()).collect();
	let covered: u64 = alloc::string::String::from_utf8_lossy(&digits).parse().unwrap_or(0);
	assert!(covered > 0, "the light's map holds a caster rather than the far plane everywhere: {output:?}");
	assert!(covered < 512 * 512, "and not the whole map, which is what a projection inside the object would write");

	// A RENDERED SCENE AND NOT A CLEAR.
	let mut distinct = alloc::vec::Vec::new();
	for pixel in frame.chunks_exact(4) {
		if !distinct.iter().any(|seen| seen == &pixel) {
			distinct.push(pixel);
		}
		if distinct.len() > 8 {
			break;
		}
	}
	assert!(distinct.len() > 8, "the frame is a rendered scene rather than a cleared surface: {} distinct colour(s)", distinct.len());

	// AND THE SHADOW IS IN THE PICTURE. One flat quad, one material, one directional light: without
	// something standing in the way every one of these pixels would carry the same light.
	let mut darkest = (u32::MAX, 0u32);
	let mut brightest = 0u32;
	for row in HEIGHT - GROUND_ROWS..HEIGHT {
		for column in 0..WIDTH {
			let at = ((row * WIDTH + column) * 4) as usize;
			let Some(pixel) = frame.get(at..at + 3) else { continue };
			// A SUM AND NOT A WEIGHTED LUMINANCE, because this surface is grey: the three channels
			// carry the same light and weighting them would be arithmetic with no question behind it.
			let light = pixel[0] as u32 + pixel[1] as u32 + pixel[2] as u32;
			if light < darkest.0 {
				darkest = (light, column);
			}
			brightest = brightest.max(light);
		}
	}
	assert!(brightest > 0, "the ground is lit at all: {brightest}");
	assert!(brightest as f32 > darkest.0 as f32 * 1.4, "part of the ground is in shadow and part is not: brightest {brightest}, darkest {} at column {}", darkest.0, darkest.1);
	// AND IT IS WHERE THE LIGHT PUTS IT. The light stands to the RIGHT of the scene and in front of
	// it, so the shadow falls to the left - a shadow on the other side is a sign flip in the
	// projection, which a test that only checked for darkness would pass.
	assert!(darkest.1 < WIDTH / 2, "the shadow falls on the side the light's direction puts it: darkest column {}", darkest.1);

	assert!(process.is_terminated(), "the run ended on its frame count: {output:?}");
}

tagged_test!(the_3d_demo_renders_the_same_frames_through_its_workers, [Display, Process, Service, Image], id = "kernel.applications.the_3d_demo_renders_the_same_frames_through_its_workers", covers = ["bin.test3d-sw", "soft3d", "rt", "kernel"]);
// THE WORKER POOL, WHERE IT RUNS. `--workers 4 --compare` shades every pass on four threads - the
// demo's own and three `rt::pool` workers - and renders it again on the demo's thread alone into
// attachments of its own, and the two must hold the same bits. The host suite holds the parallel
// path to the scalar reference on the machine that built the image; this holds it there on the
// target, with the target's threads, stacks, channels and scheduler.
//
// AND THE PROCESS ENDS, WITH ITS OWN STATUS. A pool's workers never end on their own, so a demo whose
// workers were not told would stay alive with nothing left running, and a worker that ended first
// with a status of its own would overwrite the demo's. So the run has to FINISH - not be killed -
// and report zero.
fn the_3d_demo_renders_the_same_frames_through_its_workers() {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	const WIDTH: u32 = 64;
	const HEIGHT: u32 = 48;

	let (volume, package) = scenario_packages().expect("scenario packages");
	let demo_elf = program_elf(&package, volume, b"test3d-sw").expect("test3d-sw in the package or volume");

	let (bootstrap, child) = Channel::create();
	let (stdout, child_stdout) = Channel::create();
	let (display, display_client) = Channel::create();
	let process = spawn_dynamic_test_process(sched::root_domain(), demo_elf, child);
	sched::begin_placed_execution(&process);
	send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("the demo's console");
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	bootstrap.send(Message::new(launch_context(b"--fixed --frames 3 --no-input --width 64 --height 48 --workers 4 --compare", b"vol://system"), alloc::vec::Vec::new())).expect("the demo's launch context");
	send_cap(&bootstrap, b"DISPLAY", display_client, Rights::ALL).expect("the demo's display");

	let mut host = SurfaceHost::new(display, WIDTH, HEIGHT);
	let mut output: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for _ in 0..400_000u32 {
		sched::run_until_idle_until(arch::apic::ticks().saturating_add(1));
		host.poll();
		while let Ok(message) = stdout.recv() {
			output.extend_from_slice(&message.bytes);
		}
		if process.is_terminated() {
			break;
		}
	}
	while let Ok(message) = stdout.recv() {
		output.extend_from_slice(&message.bytes);
	}
	for line in output.split(|byte| *byte == b'\n') {
		if !line.is_empty() {
			crate::serial_println!("  {}", alloc::string::String::from_utf8_lossy(line));
		}
	}
	let contains = |needle: &[u8]| output.windows(needle.len()).any(|window| window == needle);

	// The test-only scheduler records CPUs when this process's placed workers actually leave
	// an execution turn. Unlike polling current threads, it cannot miss a short tile between
	// samples. This cumulative mask proves distinct-CPU execution, not simultaneous occupancy.
	let required_cpus = (0..crate::smp::cpu_count()).filter(|&cpu| crate::smp::is_online(cpu)).count().min(3);
	// The process publishes termination just before its last thread switches out. Allow that
	// final outgoing record to arrive before disarming the observer; never wait without a bound.
	let observation_deadline = arch::apic::ticks() + 100;
	while process.is_terminated() && (sched::read_placed_execution().count_ones() as usize) < required_cpus && arch::apic::ticks() < observation_deadline {
		sched::run_until_idle_until(arch::apic::ticks() + 1);
	}
	let worker_cpus = sched::end_placed_execution();
	crate::serial_println!("  rt pool: actual placed-worker CPU mask={worker_cpus:#x}");
	assert!(worker_cpus.count_ones() as usize >= required_cpus, "placed workers actually ran on {required_cpus} distinct CPU(s), mask={worker_cpus:#x}");
	assert!(contains(b"test3d-sw: shading on 4 worker(s)"), "the demo got the three workers it asked for besides itself: {output:?}");
	assert!(host.presents >= 1, "and presented: {} present(s), {output:?}", host.presents);
	assert!(!contains(b"DIFFERED"), "no pass through the workers differs from the serial walk: {output:?}");
	// THE COUNT, READ AND NOT ONLY FOUND: a run that compared nothing prints the same line with a zero.
	let marker = b"test3d-sw: ";
	let passes: u64 = output.split(|byte| *byte == b'\n').find(|line| line.ends_with(b"worker(s) matched the serial walk")).and_then(|line| line.strip_prefix(&marker[..])).map(|rest| rest.iter().copied().take_while(u8::is_ascii_digit).collect::<alloc::vec::Vec<u8>>()).and_then(|digits| alloc::string::String::from_utf8_lossy(&digits).parse().ok()).unwrap_or(0);
	assert!(passes >= 2, "every pass of at least one frame was compared - the scene and the panel: {passes}, {output:?}");
	assert!(contains(b"3 HUD frame(s) matched the serial walk"), "the composite also compares its actual worker replay: {output:?}");

	assert!(process.is_terminated(), "the run ended on its frame count with its workers alive, and the process still finished: {output:?}");
	assert!(!process.is_killed(), "it finished rather than being killed: {output:?}");
	assert_eq!(process.exit_status(), Some(0), "and reported the demo's own status, not a worker's: {output:?}");
}

tagged_test!(the_3d_demo_executes_the_hdr_bloom_chain, [Display, Process, Service, Image], id = "kernel.applications.the_3d_demo_executes_the_hdr_bloom_chain", covers = ["bin.test3d-sw", "scene3d", "render3d", "soft3d", "render-shader", "graphics-app", "surface"]);
fn the_3d_demo_executes_the_hdr_bloom_chain() {
	use object::channel::{Channel, Message};
	use object::rights::Rights;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let elf = program_elf(&package, volume, b"test3d-sw").expect("3D demo");
	for (height, arguments, succeeds) in [
		(48u32, &b"--postprocess --fixed --no-input --width 64 --height 48 --frames 2 --workers 2 --compare --report"[..], false),
		(64u32, &b"--postprocess --fixed --no-input --width 64 --height 64 --frames 2 --workers 2 --compare --report"[..], true),
	] {
		let (bootstrap, child) = Channel::create();
		let (stdout, child_stdout) = Channel::create();
		let (display, client) = Channel::create();
		let process = spawn_dynamic_test_process(sched::root_domain(), elf, child);
		send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("stdout");
		bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("ready");
		bootstrap.send(Message::new(launch_context(arguments, b"vol://system"), alloc::vec::Vec::new())).expect("arguments");
		send_cap(&bootstrap, b"DISPLAY", client, Rights::ALL).expect("display");
		let mut host = SurfaceHost::new(display, 64, height);
		let mut output = alloc::vec::Vec::new();
		let mut frame = alloc::vec::Vec::new();
		let mut closed = false;
		for _ in 0..600_000u32 {
			sched::run_until_idle_until(arch::apic::ticks().saturating_add(1));
			let call = host.poll();
			closed |= call == Some(HostCall::Closed);
			if call == Some(HostCall::Presented) && frame.is_empty() {
				frame = read_from_object(&host.image(0), (64 * height * 4) as usize);
			}
			while let Ok(message) = stdout.recv() {
				output.extend_from_slice(&message.bytes);
			}
			if process.is_terminated() {
				break;
			}
		}
		while let Ok(message) = stdout.recv() {
			output.extend_from_slice(&message.bytes);
		}
		for line in output.split(|byte| *byte == b'\n') {
			if !line.is_empty() {
				crate::serial_println!("  {}", alloc::string::String::from_utf8_lossy(line));
			}
		}
		assert!(process.is_terminated(), "HDR phase terminated: {output:?}");
		assert!(closed, "the prepared/refused phase releases its surface: {output:?}");
		let contains = |needle: &[u8]| output.windows(needle.len()).any(|window| window == needle);
		if succeeds {
			assert_eq!(host.presents, 2, "two complete HDR frames: {output:?}");
			assert!(contains(b"HDR chain executed six downsamples, five upsamples and resolve"));
			assert!(contains(b"28 pass(es) through 2 worker(s) matched the serial walk"), "every shadow, lighting and postprocess pass agrees: {output:?}");
			assert!(contains(b"2 HUD frame(s) matched the serial walk"), "both complete HDR composites agree with serial replay: {output:?}");
			assert!(contains(b"test3d-sw: postprocess ") && contains(b"test3d-sw: HDR prepared bytes "));
			let first = &frame[..4];
			assert!(frame.chunks_exact(4).filter(|pixel| *pixel != first).count() > 64, "a shaded HDR frame reaches the surface");
		} else {
			assert_eq!(host.presents, 0, "a window too small for six levels never presents a shortened pyramid");
			assert!(!contains(b"HDR chain executed"));
		}
	}
}
