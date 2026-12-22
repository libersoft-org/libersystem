use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn fixture_workspace() -> PathBuf {
	let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
	let root = std::env::temp_dir().join(format!("liber-system-manifest-{}-{nonce}", std::process::id()));
	fs::create_dir_all(root.join("user/libs/audio/pcm")).unwrap();
	fs::create_dir_all(root.join("user/apps/tool")).unwrap();
	fs::write(root.join("user/libs/audio/pcm/Cargo.toml"), "[package]\nname='pcm'\nversion='0.0.0'\n").unwrap();
	fs::write(root.join("user/apps/tool/Cargo.toml"), "[package]\nname='tool'\nversion='0.0.0'\n").unwrap();
	root
}

fn valid_fixture() -> &'static str {
	r#"
schema = 1

[[sources]]
owner = "pcm"
path = "user/libs/audio/pcm"

[[sources]]
owner = "tool"
path = "user/apps/tool"

[[libraries]]
name = "pcm"
owner = "pcm"
destination = "lib/audio/pcm.lslib"

[[programs]]
name = "tool"
owner = "tool"
role = "tool"
linkage = "dynamic"
stage = "volume"
destination = "bin/tool.lsexe"
providers = ["pcm"]

[[factory_files]]
name = "liber-component"
kind = "sdk-component"
owner = "liber_component"
destination = "components/liber_component/app.wasm"

[[services]]
name = "tool_service"
program = "tool"
restart = "escalate"
# Every service says what a restart does to its state. Required rather than defaulted: a default
# would let a new service arrive unclassified, and the classification exists because nobody could
# otherwise say what a restart loses.
state_class = "ephemeral"
state_scope = "service"
dependencies = []

# An image without a kernel or a loader does not boot, so `Manifest::parse` requires all four
# kinds. This fixture predated that rule and had stopped parsing at all - which nothing noticed,
# because no gate ran this crate's suite. That is the inventory defect the model was written about,
# found by the gate that now runs all fifty-eight of them.
#
# One owner for all four: the rule under test is that each KIND is provided exactly once, and
# spreading them over four sources would also change what `sources.len()` asserts below.
[[boot_artifacts]]
name = "kernel"
owner = "tool"
kind = "kernel"
destination = "kernel"

[[boot_artifacts]]
name = "loader"
owner = "tool"
kind = "loader"
destination = "EFI/BOOT/BOOTX64.EFI"

[[boot_artifacts]]
name = "init-package"
owner = "tool"
kind = "init-package"
destination = "init.pkg"

[[boot_artifacts]]
name = "volume-package"
owner = "tool"
kind = "volume-package"
destination = "volume.pkg"
"#
}

#[test]
fn every_boot_artifact_kind_is_required() {
	// The rule the fixture above had silently stopped satisfying. Asserted directly so the next
	// person to touch the fixture learns which four kinds are mandatory from a failure that says
	// so, rather than from four unrelated tests going red at once.
	let root = fixture_workspace();
	for (name, kind, destination) in [
		("kernel", "kernel", "kernel"),
		("loader", "loader", "EFI/BOOT/BOOTX64.EFI"),
		("init-package", "init-package", "init.pkg"),
		("volume-package", "volume-package", "volume.pkg"),
	] {
		let stanza = format!("[[boot_artifacts]]\nname = \"{name}\"\nowner = \"tool\"\nkind = \"{kind}\"\ndestination = \"{destination}\"\n");
		let without = valid_fixture().replace(&stanza, "");
		assert_ne!(without, valid_fixture(), "the {kind} stanza must actually be removed, or this proves nothing");
		let error = Manifest::parse(&without, &root).unwrap_err().to_string();
		assert!(error.contains("no artifact provides"), "an image with no {kind} must be refused, got: {error}");
	}
	fs::remove_dir_all(root).unwrap();
}

#[test]
fn canonical_model_sorts_entities_and_edges() {
	let root = fixture_workspace();
	let manifest = Manifest::parse(valid_fixture(), &root).unwrap();
	assert_eq!(manifest.sources.len(), 2);
	assert_eq!(manifest.programs.len(), 1);
	assert_eq!(manifest.services.len(), 1);
	assert_eq!(manifest.libraries.len(), 1);
	assert_eq!(manifest.source_path("pcm"), Some("user/libs/audio/pcm"));
	let canonical = manifest.canonical_json().unwrap();
	assert!(canonical.contains("\"tool_service\""));
	let first = "[[sources]]\nowner = \"pcm\"\npath = \"user/libs/audio/pcm\"\n\n[[sources]]\nowner = \"tool\"\npath = \"user/apps/tool\"";
	let second = "[[sources]]\nowner = \"tool\"\npath = \"user/apps/tool\"\n\n[[sources]]\nowner = \"pcm\"\npath = \"user/libs/audio/pcm\"";
	let reordered = valid_fixture().replace(first, second);
	assert_eq!(Manifest::parse(&reordered, &root).unwrap().canonical_json().unwrap(), canonical);
	fs::remove_dir_all(root).unwrap();
}

#[test]
fn validation_aggregates_schema_reference_path_and_cycle_errors() {
	let root = fixture_workspace();
	let invalid = valid_fixture().replace("schema = 1", "schema = 9").replace("providers = [\"pcm\"]", "providers = [\"missing\"]").replace("dependencies = []", "dependencies = [\"tool_service\"]").replace("destination = \"bin/tool.lsexe\"", "destination = \"../tool\"");
	let error = Manifest::parse(&invalid, &root).unwrap_err().to_string();
	assert!(error.contains("unsupported version 9"));
	assert!(error.contains("unknown library missing"));
	assert!(error.contains("invalid normalized relative path"));
	assert!(error.contains("self dependency edge"));
	fs::remove_dir_all(root).unwrap();
}

#[test]
fn unknown_fields_fail_during_deserialization() {
	let root = fixture_workspace();
	let error = Manifest::parse(&valid_fixture().replace("schema = 1", "schema = 1\nextra = true"), &root).unwrap_err().to_string();
	assert!(error.contains("unknown field"));
	fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_built_payload_must_name_what_builds_it() {
	// The SDK payload is the one staged artifact with no source path, and its provenance is what
	// puts `src/sdk` in the system volume's freshness model. Without an owner the volume's staleness
	// digest could not see an SDK edit at all: change the SDK, rebuild nothing, and a guest ran the
	// previous `app.wasm` against a digest that agreed the volume was current.
	let root = fixture_workspace();
	let without_owner = valid_fixture().replace("owner = \"liber_component\"\n", "");
	let error = Manifest::parse(&without_owner, &root).expect_err("an sdk-component with no owner must be refused");
	assert!(format!("{error:?}").contains("require the component that builds them"), "got {error:?}");

	// And the converse: a checked-in source file takes its provenance from its path, so naming an
	// owner there would be a second answer to a question that already has one.
	fs::create_dir_all(root.join("volume")).unwrap();
	fs::write(root.join("volume/hello.txt"), "hello").unwrap();
	let source_with_owner = format!("{}\n[[factory_files]]\nname = \"hello\"\nkind = \"source\"\nsource = \"volume/hello.txt\"\nowner = \"liber_component\"\ndestination = \"hello.txt\"\n", valid_fixture());
	let error = Manifest::parse(&source_with_owner, &root).expect_err("a source factory file with an owner must be refused");
	assert!(format!("{error:?}").contains("take their provenance from their source path"), "got {error:?}");
}

#[test]
fn factory_files_cover_the_source_tree_and_enforce_the_layout() {
	let root = fixture_workspace();
	fs::create_dir_all(root.join("volume/audio")).unwrap();
	fs::write(root.join("volume/hello.txt"), "hello").unwrap();
	fs::write(root.join("volume/audio/test.mp3"), "mp3").unwrap();
	let fixture = format!("{}\n[[factory_files]]\nname = \"hello\"\nkind = \"source\"\nsource = \"volume/hello.txt\"\ndestination = \"hello.txt\"\n\n[[factory_files]]\nname = \"audio-demo\"\nkind = \"source\"\nsource = \"volume/audio/test.mp3\"\ndestination = \"audio/test.mp3\"\n", valid_fixture());
	let manifest = Manifest::parse(&fixture, &root).unwrap();
	assert_eq!(manifest.factory_files.len(), 3);
	let invalid = fixture.replace("destination = \"audio/test.mp3\"", "destination = \"share/test.mp3\"");
	let error = Manifest::parse(&invalid, &root).unwrap_err().to_string();
	assert!(error.contains("expected audio/test.mp3"));
	let without_component = fixture.replace("\n[[factory_files]]\nname = \"liber-component\"\nkind = \"sdk-component\"\nowner = \"liber_component\"\ndestination = \"components/liber_component/app.wasm\"\n", "");
	let error = Manifest::parse(&without_component, &root).unwrap_err().to_string();
	assert!(error.contains("no SDK component payload is declared"));
	fs::remove_dir_all(root).unwrap();
}

#[test]
fn volume_program_roles_have_exact_destinations() {
	let root = fixture_workspace();
	let helper = valid_fixture().replace("role = \"tool\"", "role = \"helper\"").replace("destination = \"bin/tool.lsexe\"", "destination = \"libexec/tool.lsexe\"");
	Manifest::parse(&helper, &root).unwrap();
	let nested = helper.replace("destination = \"libexec/tool.lsexe\"", "destination = \"libexec/tool/private/tool.lsexe\"");
	let error = Manifest::parse(&nested, &root).unwrap_err().to_string();
	assert!(error.contains("expected libexec/tool.lsexe"));
	fs::remove_dir_all(root).unwrap();
}

#[test]
fn runtime_paths_require_their_declared_owner_and_destination() {
	let root = fixture_workspace();
	fs::create_dir_all(root.join("user/services/core")).unwrap();
	fs::write(root.join("user/services/core/Cargo.toml"), "[package]\nname='services'\nversion='0.0.0'\n").unwrap();
	let fixture = format!("{}\n[[sources]]\nowner = \"services\"\npath = \"user/services/core\"\n\n[[programs]]\nname = \"config_service\"\nowner = \"services\"\nrole = \"service\"\nlinkage = \"dynamic\"\nstage = \"volume\"\ndestination = \"libexec/config_service/config_service.lsexe\"\n\n[[runtime_paths]]\nname = \"config-tree\"\nowner = \"config_service\"\ndestination = \"libexec/config_service/config.tree\"\n", valid_fixture());
	Manifest::parse(&fixture, &root).unwrap();
	let invalid = fixture.replace("destination = \"libexec/config_service/config.tree\"", "destination = \"config.tree\"");
	let error = Manifest::parse(&invalid, &root).unwrap_err().to_string();
	assert!(error.contains("expected libexec/config_service/config.tree"));
	fs::remove_dir_all(root).unwrap();
}

// The driver registry's own checks, each watched to REFUSE. A validation nobody has seen say no is
// a validation that might not be wired up at all - which is how this manifest came to have three
// hand-maintained lists that agreed with each other and with nothing else.
#[test]
fn the_driver_registry_refuses_what_it_says_it_refuses() {
	let root = fixture_workspace();
	let errors = |text: &str| -> String { Manifest::parse(text, &root).err().map(|error| error.to_string()).unwrap_or_default() };
	// A driver program appended to the ordinary fixture, so everything else about it is valid and
	// only the thing under test is wrong.
	let with = |driver: &str| -> String { format!("{}\n[[programs]]\nname = \"a_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/a_driver.lsexe\"\n{driver}", valid_fixture()) };
	const ORDINARY: &str = "\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"trusted-untranslated\"\nmatch = [{ transport = \"virtio-pci\", virtio-type = 2 }]\n";

	// The shape it is built for parses, so every refusal below is about the one thing it changes.
	assert_eq!(errors(&with(ORDINARY)), "", "the ordinary shape must validate");

	// A DRIVER WITH NO RULES is one nothing can ever select - staged, costing image space, and
	// indistinguishable at runtime from a driver whose hardware is absent.
	assert!(errors(&with("")).contains("binding rules"), "a driver without rules must be refused: {}", errors(&with("")));

	// An empty match list is the same thing written differently.
	let empty = ORDINARY.replace("[{ transport = \"virtio-pci\", virtio-type = 2 }]", "[]");
	assert!(errors(&with(&empty)).contains("selects nothing"), "{}", errors(&with(&empty)));

	// A RULE THE SYSTEM CANNOT ANSWER fails to PARSE rather than never matching. That is what the
	// closed rule set buys: the difference between a typo caught at build time and a driver that
	// silently never binds.
	let unknown = ORDINARY.replace("virtio-type = 2", "usb-class = 3");
	assert!(!errors(&with(&unknown)).is_empty(), "a rule naming something discovery does not report must not parse");

	// A RULE WITH NO PREDICATES selects every device on the machine.
	let everything = ORDINARY.replace("[{ transport = \"virtio-pci\", virtio-type = 2 }]", "[{}]");
	assert!(errors(&with(&everything)).contains("EVERY device"), "{}", errors(&with(&everything)));

	// A CONJUNCTION NARROWS, so two entries that share a predicate but differ on another do not
	// overlap - which is exactly the development console beside the ordinary one. Watched, because
	// getting this wrong in the other direction is what the first version did: predicates named for
	// one field under two names could not be compared at all, and the check refused the real
	// manifest on its first run.
	let narrowed = format!("{}{}\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"trusted-untranslated\"\nmatch = [{{ transport = \"virtio-pci\", virtio-type = 2, pci-address = {{ bus = 0, dev = 30, func = 0 }} }}]\npriority = \"quirk\"\n", with(ORDINARY), "\n[[programs]]\nname = \"b_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/b_driver.lsexe\"\n");
	assert_eq!(errors(&narrowed), "", "a narrower rule at a higher priority is arbitration, not ambiguity");

	// ------------------------------------------------- the keys have relations
	//
	// A CLOSED SET IS NOT A COHERENT ONE. Everything above asks whether a rule HAS predicates;
	// these ask whether they mean anything together. Each one is watched to refuse, because a
	// validator nobody has seen refuse is a validator that accepts.
	let rule = |predicates: &str| -> String { ORDINARY.replace("transport = \"virtio-pci\", virtio-type = 2", predicates) };

	// 1. The transport and the virtio type cite one specification between them, and either alone is
	//    half a citation.
	let bare_transport = rule("transport = \"virtio-pci\"");
	assert!(errors(&with(&bare_transport)).contains("matches every virtio function"), "{}", errors(&with(&bare_transport)));
	let bare_type = rule("virtio-type = 2");
	assert!(errors(&with(&bare_type)).contains("virtio-pci function"), "{}", errors(&with(&bare_type)));
	// And `plain-pci` is a predicate, not an absence: it says what a function is NOT, so the rule
	// still has to say what it is.
	let plain_alone = rule("transport = \"plain-pci\"");
	assert!(errors(&with(&plain_alone)).contains("still has to say what it is"), "{}", errors(&with(&plain_alone)));
	let plain_with_type = rule("transport = \"plain-pci\", virtio-type = 2");
	assert!(errors(&with(&plain_with_type)).contains("no virtio type"), "{}", errors(&with(&plain_with_type)));

	// 2 and 3. The class triple is a hierarchy: subclass 3 means one thing under class 0c and
	//    another under 03, so a level without the one above it matches whatever shares the number.
	let orphan_subclass = rule("pci-subclass = 3");
	assert!(errors(&with(&orphan_subclass)).contains("defined WITHIN a class"), "{}", errors(&with(&orphan_subclass)));
	let orphan_interface = rule("pci-class = 12, pci-interface = 48");
	assert!(errors(&with(&orphan_interface)).contains("class AND subclass"), "{}", errors(&with(&orphan_interface)));

	// 4. A product number is a part in a vendor's catalogue, and two vendors number independently.
	let orphan_product = rule("pci-class = 12, pci-product = 4096");
	assert!(errors(&with(&orphan_product)).contains("vendor's catalogue"), "{}", errors(&with(&orphan_product)));

	// 5. VENDOR, PRODUCT AND ADDRESS NARROW; THEY NEVER SELECT. A rule built only from them binds a
	//    driver to whatever occupies a slot - which is how a driver comes to be handed hardware it
	//    cannot drive.
	let vendor_alone = rule("pci-vendor = 6900");
	assert!(errors(&with(&vendor_alone)).contains("only NARROW"), "{}", errors(&with(&vendor_alone)));
	let address_alone = rule("pci-address = { bus = 0, dev = 30, func = 0 }");
	assert!(errors(&with(&address_alone)).contains("only NARROW"), "{}", errors(&with(&address_alone)));
	// AND THERE IS NO EXCEPTION FOR THE DEVELOPMENT CONSOLE, which is the rule this milestone very
	// nearly wrote one for. Its real rule names the transport, the virtio type AND the address -
	// all three - and that is what the manifest says today.
	let console = rule("transport = \"virtio-pci\", virtio-type = 3, pci-address = { bus = 0, dev = 30, func = 0 }");
	assert_eq!(errors(&with(&console)), "", "an address NARROWING a standard identity is exactly what a pinned device is");

	// A QUIRK IS A NARROWING TOO, and this is what one looks like written correctly: a rule that
	// says which part it is a quirk for, on top of a rule that already says what the device is.
	let quirk = rule("transport = \"virtio-pci\", virtio-type = 2, pci-vendor = 6900, pci-product = 4162");
	assert_eq!(errors(&with(&quirk)), "", "a vendor and product narrowing a virtio rule is a quirk, which is what they are for");

	// A PINNED DRIVER HAS TO PROVIDE `block`, WHICH IS WHAT KEEPS THE BOOTSTRAP EXCEPTION SMALL.
	//
	// `init.pkg` is the thing that grows quietly - it is read before any storage exists, so everything
	// in it is loaded on every boot whether the hardware is there or not. The one reason to bind before
	// there is a volume is that the volume may be on this driver's disk.
	//
	// BUILT RATHER THAN PATCHED. A `.replace("stage = \"volume\"", ..)` over the whole fixture hits
	// the FIRST program in it, which is not the driver under test - so the case passed while proving
	// something about an unrelated entry. Watched: with the check removed the assertion still failed,
	// but the message named `programs.tool`.
	let pinned = |driver: &str| -> String { format!("{}\n[[programs]]\nname = \"a_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"pinned\"\ndestination = \"a_driver.lsexe\"\n{driver}", valid_fixture()) };
	let providing = |kind: &str| -> String { format!("{ORDINARY}provides = [{{ kind = \"{kind}\", most = 1 }}]\n") };
	for driver in [String::from(ORDINARY), providing("net")] {
		let reported = errors(&pinned(&driver));
		assert!(reported.contains("only a driver that provides `block` belongs in init.pkg"), "a pinned driver that provides no block device must be refused: {reported}");
		assert!(reported.contains("a_driver.stage"), "and the refusal must name the entry and the key it is about: {reported}");
	}
	assert_eq!(errors(&pinned(&providing("block"))), "", "a pinned driver that provides `block` is what init.pkg is for");
	// AND PROVIDING `block` DOES NOT PIN A DRIVER: a removable disk's driver loads from the volume.
	assert_eq!(errors(&with(&providing("block"))), "", "a volume-staged block provider stays allowed");
	// THE LIFECYCLE SAYS WHAT A DRIVER BINDS TO, and never where it is staged.
	let staging = ORDINARY.replace("controller", "boot-critical");
	assert!(errors(&with(&staging)).contains("boot-critical"), "a lifecycle naming a staging fact must not parse: {}", errors(&with(&staging)));

	// TWO ENTRIES THAT CAN MATCH ONE NODE at the same priority means the answer depends on
	// enumeration order, which is what the milestone forbids by name.
	let second = "\n[[programs]]\nname = \"b_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/b_driver.lsexe\"\n";
	let ambiguous = format!("{}{second}{ORDINARY}", with(ORDINARY));
	assert!(errors(&ambiguous).contains("enumeration order"), "{}", errors(&ambiguous));

	// The SAME pair at different priorities is not ambiguous - that is what a priority is for, and
	// a quirk outranking a generic entry on one device is the mechanism working.
	let arbitrated = format!("{}{second}{ORDINARY}priority = \"quirk\"\n", with(ORDINARY));
	assert_eq!(errors(&arbitrated), "", "a quirk and a generic entry are arbitrated, not ambiguous");

	// BINDING RULES ON A NON-DRIVER are rules nothing consults.
	let misplaced = with(ORDINARY).replace("role = \"driver\"", "role = \"tool\"").replace("destination = \"drivers/a_driver.lsexe\"", "destination = \"bin/a_driver.lsexe\"");
	assert!(errors(&misplaced).contains("nothing will consult"), "{}", errors(&misplaced));
}

#[test]
fn an_ordinary_ethernet_controller_is_not_offered_to_the_virtio_network_driver() {
	// THE TEST THAT KEEPS THE FIRST DRAFT'S BUG OUT.
	//
	// P02M0163's first draft prescribed moving the virtio rows to PCI class. For `virtio_net` that
	// is class `02/00` - Ethernet controller - which matches EVERY network card ever made, and
	// hands a virtio driver hardware it cannot drive. The prescription was deleted; this is what
	// stops it coming back.
	//
	// The real rule pins the TRANSPORT, so the question a rule asks is "is this a virtio-pci
	// function whose virtio type is 1", and a plain Ethernet controller answers no at the first
	// predicate.
	let virtio_net = MatchRule { transport: Some(TRANSPORT_VIRTIO_PCI), virtio_type: Some(1), ..MatchRule::default() };
	let ordinary_nic = MatchRule { transport: Some(TRANSPORT_PLAIN_PCI), pci_class: Some(0x02), pci_subclass: Some(0x00), ..MatchRule::default() };
	assert!(!virtio_net.overlaps(ordinary_nic), "a virtio-pci rule and a plain-pci rule name disjoint sets of functions");

	// AND THE VERSION THAT WOULD HAVE BEEN WRONG, so the difference is on the record rather than in
	// a comment: a virtio-net rule written as a class match DOES collide with every Ethernet card.
	let by_class_alone = MatchRule { pci_class: Some(0x02), pci_subclass: Some(0x00), ..MatchRule::default() };
	assert!(by_class_alone.overlaps(ordinary_nic), "which is exactly why the rule is not written that way");
}

#[test]
fn two_identical_controllers_do_not_collide_and_a_pinned_one_narrows() {
	// Two functions of one kind are one rule matching twice, which is what a driver per device
	// means - not an ambiguity. The registry's ambiguity check is about two ENTRIES that could both
	// claim one function, and one entry claiming two functions is the ordinary case.
	let console = MatchRule { transport: Some(TRANSPORT_VIRTIO_PCI), virtio_type: Some(3), ..MatchRule::default() };
	let pinned = MatchRule { transport: Some(TRANSPORT_VIRTIO_PCI), virtio_type: Some(3), pci_address: Some(PciAddress { bus: 0, dev: 30, func: 0 }), ..MatchRule::default() };
	// They DO overlap - the pinned one is a subset - and that is arbitration by priority rather
	// than ambiguity, which is why the registry compares priorities before it refuses.
	assert!(console.overlaps(pinned), "a narrowing overlaps what it narrows; the priority is what separates them");

	// Two rules that differ on the virtio type cannot both match one function, whatever else they
	// leave unasked.
	let block = MatchRule { transport: Some(TRANSPORT_VIRTIO_PCI), virtio_type: Some(2), ..MatchRule::default() };
	assert!(!console.overlaps(block));
}

#[test]
fn the_xhci_row_is_a_class_triple_and_no_longer_a_liber_system_number() {
	// `device-type = 256` was `DEVICE_TYPE_XHCI`, a constant invented for this table, standing in
	// for the class triple the PCI scan had already resolved. A number this system made up is not a
	// standards identity, and a rule written against one cannot be checked against a specification.
	let xhci = MatchRule { transport: Some(TRANSPORT_PLAIN_PCI), pci_class: Some(0x0c), pci_subclass: Some(0x03), pci_interface: Some(0x30), ..MatchRule::default() };
	// A USB controller that is NOT xHCI - the same class and subclass, an earlier interface - is a
	// different controller, and the interface byte is what says so.
	let ehci = MatchRule { transport: Some(TRANSPORT_PLAIN_PCI), pci_class: Some(0x0c), pci_subclass: Some(0x03), pci_interface: Some(0x20), ..MatchRule::default() };
	assert!(!xhci.overlaps(ehci), "the programming interface is what distinguishes xHCI from EHCI, and the rule names it");
}

#[test]
fn a_requirement_nothing_in_the_image_produces_is_refused_when_the_registry_is_built() {
	// A driver waiting for a kind no entry declares waits FOR EVER, and at runtime that reads
	// exactly like hardware that is absent - which is the one thing a machine is allowed to look
	// like. Decidable here, over a closed set of kinds, and nowhere else.
	let root = fixture_workspace();
	let errors = |text: &str| -> String { Manifest::parse(text, &root).err().map(|error| error.to_string()).unwrap_or_default() };
	let driver = |extra: &str| -> String { format!("{}\n[[programs]]\nname = \"a_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/a_driver.lsexe\"\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"trusted-untranslated\"\nmatch = [{{ transport = \"virtio-pci\", virtio-type = 2 }}]\n{extra}", valid_fixture()) };

	// The shape it is built for parses.
	assert_eq!(errors(&driver("provides = [{ kind = \"block\", most = 1 }]\n")), "", "a driver that publishes what it declares must validate");

	// A requirement with no producer anywhere in the image.
	let orphan = driver("requires = [\"usb-bus\"]\n");
	assert!(errors(&orphan).contains("wait for ever"), "{}", errors(&orphan));

	// A driver requiring what it publishes: a cycle of one, and the shortest kind to miss.
	let itself = driver("requires = [\"block\"]\nprovides = [{ kind = \"block\", most = 1 }]\n");
	assert!(errors(&itself).contains("waiting for itself"), "{}", errors(&itself));

	// `most = 0` declares a publication that may never happen, which is what leaving the row out
	// already says.
	let never = driver("provides = [{ kind = \"block\", most = 0 }]\n");
	assert!(errors(&never).contains("leaving the row out"), "{}", errors(&never));

	// A kind this system does not have fails to PARSE, like every other closed set here.
	let unknown = driver("provides = [{ kind = \"quantum\", most = 1 }]\n");
	assert!(!errors(&unknown).is_empty(), "an unknown provider kind must not parse");

	// AND NO ENTRY MAY DECLARE MORE CONNECTIONS THAN A DRIVER CAN SERVE.
	//
	// `consumers` is the bound DeviceManager mints against; the driver library holds a fixed set of
	// endpoints and CLOSES a `CONNECT` it cannot place. An entry declaring more describes a provider
	// whose extra consumers are minted and then hung up on, which a consumer reads as a connection
	// that ended rather than one it was never going to get. The two numbers live in different
	// crates - one host, one `no_std` - so nothing but this makes them agree.
	//
	// AND THE NUMBERS BELOW ARE DERIVED FROM THE BOUND RATHER THAN SPELLED OUT, which is the whole
	// point of a test whose subject is two constants agreeing: a version of this that wrote `8` in
	// four places failed the day the bound moved to sixteen, and what it reported was its own
	// arithmetic rather than a disagreement between the crates.
	let limit = MAX_PROVIDER_CLIENTS;
	let at_the_limit = driver(&format!("provides = [{{ kind = \"block\", most = {limit}, consumers = 1 }}]\n"));
	assert_eq!(errors(&at_the_limit), "", "an entry declaring exactly what a driver serves is not over it");
	let past_it = driver(&format!("provides = [{{ kind = \"block\", most = {}, consumers = 1 }}]\n", limit + 1));
	assert!(errors(&past_it).contains("a driver serves at most"), "{}", errors(&past_it));
	// AND IT IS THE PRODUCT AND NOT THE ROW COUNT: `most` publications of `consumers` each.
	let product = driver(&format!("provides = [{{ kind = \"block\", most = 2, consumers = {} }}]\n", limit / 2 + 1));
	assert!(errors(&product).contains("a driver serves at most"), "{}", errors(&product));
	// AND IT IS THE SUM ACROSS KINDS, not one row at a time: they are all served out of one set.
	let across_kinds = driver(&format!("provides = [{{ kind = \"block\", most = 1, consumers = {} }}, {{ kind = \"usb-bus\", most = 1, consumers = {} }}]\n", limit, limit));
	assert!(errors(&across_kinds).contains("a driver serves at most"), "{}", errors(&across_kinds));
}

#[test]
fn two_drivers_each_waiting_for_the_other_are_refused_rather_than_discovered_on_a_machine() {
	// A STRUCTURAL CYCLE ACROSS ENTRIES. Neither can ever bind, and on a machine both simply never
	// come up - which looks like two absent devices and is actually a broken image.
	let root = fixture_workspace();
	let errors = |text: &str| -> String { Manifest::parse(text, &root).err().map(|error| error.to_string()).unwrap_or_default() };
	let entry = |name: &str, kind: &str, wants: &str, virtio: u32| -> String { format!("\n[[programs]]\nname = \"{name}\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/{name}.lsexe\"\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"trusted-untranslated\"\nmatch = [{{ transport = \"virtio-pci\", virtio-type = {virtio} }}]\nrequires = [\"{wants}\"]\nprovides = [{{ kind = \"{kind}\", most = 1 }}]\n") };
	// a publishes block and wants usb-bus; b publishes usb-bus and wants block.
	let cycle = format!("{}{}{}", valid_fixture(), entry("a_driver", "block", "usb-bus", 2), entry("b_driver", "usb-bus", "block", 16));
	assert!(errors(&cycle).contains("structural cycle"), "{}", errors(&cycle));

	// AND THE SAME TWO WITHOUT THE CYCLE VALIDATE, so the check is refusing the cycle and not the
	// shape of the declaration.
	let fine = format!("{}{}{}", valid_fixture(), entry("a_driver", "block", "usb-bus", 2), entry("b_driver", "usb-bus", "block", 16).replace("requires = [\"block\"]\n", ""));
	assert_eq!(errors(&fine), "", "one driver requiring another's output is the ordinary case: {}", errors(&fine));
}

#[test]
fn a_heartbeat_deadline_of_zero_or_past_the_ceiling_is_refused() {
	// A DEADLINE OF ZERO IS NOT STRICT SUPERVISION, IT IS NONE: `wait_any` reads 0 as no timeout,
	// so an entry declaring it would look like the most responsive driver in the machine. And an
	// entry that may name any deadline it likes is an entry that can opt out, which is why the
	// ceiling is one shared policy constant rather than a per-entry opinion.
	let root = fixture_workspace();
	let errors = |text: &str| -> String { Manifest::parse(text, &root).err().map(|error| error.to_string()).unwrap_or_default() };
	let driver = |extra: &str| -> String { format!("{}\n[[programs]]\nname = \"a_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/a_driver.lsexe\"\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"trusted-untranslated\"\nmatch = [{{ transport = \"virtio-pci\", virtio-type = 2 }}]\n{extra}", valid_fixture()) };

	// Absent is legitimate: a driver that stands on its channel and does nothing else is not
	// heartbeat-supervised, and saying so by leaving the key out is honest.
	assert_eq!(errors(&driver("")), "", "a driver with no declared deadline must validate");
	assert_eq!(errors(&driver("heartbeat-deadline = 1\n")), "", "the shortest legal deadline");
	assert_eq!(errors(&driver("heartbeat-deadline = 100\n")), "", "the ceiling itself is legal");

	let zero = driver("heartbeat-deadline = 0\n");
	assert!(errors(&zero).contains("would not be supervised at all"), "{}", errors(&zero));
	let past = driver("heartbeat-deadline = 101\n");
	assert!(errors(&past).contains("can opt out"), "{}", errors(&past));
}

#[test]
fn a_suspend_deadline_of_zero_or_past_the_ceiling_is_refused_and_every_shipped_driver_declares_one() {
	// ABSENT IS A DRIVER WITHOUT THE EXCHANGE, which DeviceManager names when it refuses a sleep; ZERO would hold a
	// sleep for ever on a driver that never answered; the ceiling is the protocol's, not the entry's.
	let root = fixture_workspace();
	let errors = |text: &str| -> String { Manifest::parse(text, &root).err().map(|error| error.to_string()).unwrap_or_default() };
	let driver = |extra: &str| -> String { format!("{}\n[[programs]]\nname = \"a_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/a_driver.lsexe\"\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"trusted-untranslated\"\nmatch = [{{ transport = \"virtio-pci\", virtio-type = 2 }}]\n{extra}", valid_fixture()) };
	assert_eq!(errors(&driver("")), "");
	assert_eq!(errors(&driver("suspend-deadline = 1\n")), "");
	assert_eq!(errors(&driver("suspend-deadline = 1000\n")), "", "the ceiling itself is legal");
	assert!(errors(&driver("suspend-deadline = 0\n")).contains("hold the sleep for ever"), "{}", errors(&driver("suspend-deadline = 0\n")));
	assert!(errors(&driver("suspend-deadline = 1001\n")).contains("past the ceiling"), "{}", errors(&driver("suspend-deadline = 1001\n")));
	// EVERY DRIVER THE IMAGE SHIPS CARRIES THE EXCHANGE - through its own step or the common one - so every entry says
	// how long it may take; one without it would refuse every sleep on a machine that binds it.
	let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
	let manifest = Manifest::load_workspace(&workspace).expect("the production manifest must validate");
	let silent: Vec<String> = manifest.programs.iter().filter_map(|(name, program)| program.driver.as_ref().filter(|driver| driver.suspend_deadline.is_none()).map(|_| name.to_string())).collect();
	assert!(silent.is_empty(), "drivers without a suspend-deadline: {silent:?}");
}

#[test]
fn generated_volume_services_wait_for_storage_despite_name_order() {
	let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
	let manifest = Manifest::load_workspace(&workspace).expect("the production manifest must validate");
	fn startup(manifest: &Manifest) -> Vec<String> {
		// Read the generator's actual emitted rows, including its sorted names and deps.
		let generated = service_manifest_source(manifest);
		let rows = generated
			.lines()
			.filter_map(|line| {
				let line = line.trim().strip_prefix("Service { name: b\"")?;
				let name = line.split('"').next().unwrap().to_owned();
				let dependencies = line.split("deps: &[").nth(1).unwrap().split("] },").next().unwrap();
				let dependencies = dependencies.split("b\"").skip(1).map(|part| part.split('"').next().unwrap().to_owned()).collect::<Vec<_>>();
				Some((name, dependencies))
			})
			.collect::<Vec<_>>();
		assert_eq!(rows.len(), manifest.services.len());
		assert!(rows.windows(2).all(|rows| rows[0].0 < rows[1].0), "the generator is name-sorted, not topologically sorted");
		let dependencies = rows.iter().map(|(_, deps)| deps.iter().map(|name| name.as_bytes()).collect::<Vec<_>>()).collect::<Vec<_>>();
		let mut order = Vec::new();
		loop {
			let before = order.len();
			let mut cursor = 0;
			while let Some(index) = service_logic::service_lifecycle::next_startable(cursor, rows.len(), |index| !order.contains(&rows[index].0), |index| &dependencies[index], |dep| order.iter().any(|name: &String| name.as_bytes() == dep)) {
				cursor = index + 1;
				order.push(rows[index].0.clone());
			}
			if before == order.len() {
				break;
			}
		}
		assert_eq!(order.len(), rows.len(), "the dependency scheduler must reach every service");
		order
	}
	let follows_storage = |order: &[String], volume: &str| order.iter().position(|name| name == volume).unwrap() > order.iter().position(|name| name == "storage_service").unwrap();
	let order = startup(&manifest);
	for volume in ["iso_storage", "media_storage", "udf_storage"] {
		assert!(follows_storage(&order, volume), "{volume} started before storage_service");
	}
	// Restore the missing edges fixed by ad3e28c7; the already-correct scheduler
	// cannot infer an undeclared dependency from a service's name or its program.
	let mut negative = manifest.clone();
	for service in negative.services.values_mut().filter(|service| ["iso_storage", "media_storage", "udf_storage"].contains(&service.name.as_str())) {
		service.dependencies.retain(|dependency| dependency.as_str() != "storage_service");
	}
	let negative_order = startup(&negative);
	assert!(!["iso_storage", "media_storage", "udf_storage"].iter().all(|volume| follows_storage(&negative_order, volume)), "removing the dependencies must fail the same startup-order oracle");
}

#[test]
fn every_driver_declares_its_dma_policy_and_nothing_else_may() {
	// THE POLICY IS A REQUIRED, CLOSED FIELD. Absence is refused rather than defaulted - a driver
	// that masters the bus without saying so is the silent default this field removes - an unknown
	// value fails to parse rather than never matching, and a non-driver row cannot carry one because
	// only `[programs.driver]` can, and that table is refused on every other role.
	let root = fixture_workspace();
	let errors = |text: &str| -> String { Manifest::parse(text, &root).err().map(|error| error.to_string()).unwrap_or_default() };
	let with = |driver: &str| -> String { format!("{}\n[[programs]]\nname = \"a_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/a_driver.lsexe\"\n{driver}", valid_fixture()) };
	let declared = |policy: &str| -> String { format!("\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"{policy}\"\nmatch = [{{ transport = \"virtio-pci\", virtio-type = 2 }}]\n") };
	for policy in ["none", "iommu-required", "trusted-untranslated"] {
		assert_eq!(errors(&with(&declared(policy))), "", "{policy} is one of the three declared policies");
		let manifest = Manifest::parse(&with(&declared(policy)), &root).unwrap();
		let driver = manifest.programs.values().find(|program| program.name.as_str() == "a_driver").and_then(|program| program.driver.as_ref()).expect("the driver row");
		assert_eq!(driver.dma.name(), policy, "and it reads back as itself");
	}
	assert_eq!(DmaPolicy::None.wire(), 0);
	assert_eq!(DmaPolicy::IommuRequired.wire(), 1);
	assert_eq!(DmaPolicy::TrustedUntranslated.wire(), 2);
	// Absent: refused, not defaulted.
	let absent = "\n[programs.driver]\nlifecycle = \"controller\"\nmatch = [{ transport = \"virtio-pci\", virtio-type = 2 }]\n";
	let missing = errors(&with(absent));
	assert!(missing.contains("missing field `dma`"), "a driver with no DMA policy must be refused: {missing}");
	// Unknown: refused at parse time.
	let unknown = errors(&with(&declared("untranslated")));
	assert!(unknown.contains("unknown variant"), "an unknown policy must fail to parse: {unknown}");
	// On a service: the whole `[programs.driver]` table is refused there, policy and all.
	let on_service = format!("{}\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"none\"\nmatch = [{{ transport = \"virtio-pci\", virtio-type = 2 }}]\n", valid_fixture());
	let refused = errors(&on_service);
	assert!(refused.contains("rules nothing will consult"), "a policy on a non-driver row must be refused: {refused}");
	fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_production_manifest_classifies_every_staged_driver() {
	// THE MIGRATION TABLE, ASSERTED. Every driver row the image stages carries a policy it DECLARES -
	// a row that arrived unclassified cannot exist, because the manifest refuses it - and
	// `virtio_net` cannot quietly be reclassified to keep a degraded machine's network.
	//
	// ALL THREE POLICIES ARE IN USE, and this test used to say otherwise (corrected 2026-09-17, which
	// is the same correction its kernel twin took a day earlier and this half did not). It asserted
	// that the network driver requires translation and EVERY OTHER ROW is the trusted exception,
	// which was a true description of the table on the day it was written and became a frozen list
	// rather than a rule. `sdhci` is the first driver to declare `none`: its first slice moves every
	// block through the controller's data port, so it never hands the controller a physical address,
	// and bus mastering stays off. A driver that genuinely masters nothing is the case that policy
	// exists to express, and the first one arriving should not fail a test for doing so.
	let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
	let manifest = Manifest::load_workspace(&workspace).expect("the production manifest must validate");
	let drivers: Vec<(&str, DmaPolicy)> = manifest.programs.values().filter_map(|program| program.driver.as_ref().map(|driver| (program.name.as_str(), driver.dma))).collect();
	assert!(!drivers.is_empty(), "the image stages drivers");
	for (name, policy) in &drivers {
		let expected = match *name {
			"virtio_net" => DmaPolicy::IommuRequired,
			// THE CARD READER MASTERS THE BUS NOW, since ADMA2 replaced the PIO transfer path: a
			// descriptor table is memory the CONTROLLER reads, which is what `none` said it never
			// did - and said by ENFORCEMENT, since a claim under that policy mints no DMA buffer.
			"sdhci" => DmaPolicy::TrustedUntranslated,
			// THE IN-GUEST FIXTURES MASTER NOTHING: each binds a QEMU test function only to hold a
			// binding, never maps it, and publishes what it emulates over ordinary channels.
			"bt_fixture" | "power_fixture" | "smartcard_fixture" | "modem_fixture" | "camera_fixture" | "midi_fixture" | "admin_fixture" | "gamepad_fixture" => DmaPolicy::None,
			// A PLATFORM ROW'S DRIVER MASTERS NOTHING, and the kernel refuses a platform claim whose entry declares
			// DMA: the TPM driver moves every command through the interface's own buffer registers, and the
			// console UART's driver every byte through its data register.
			"tpm_driver" | "uart16550" | "console_uart" => DmaPolicy::None,
			// AND PERSISTENT MEMORY: the range is memory the driver copies to and from, and nothing is mastered.
			"nvdimm" => DmaPolicy::None,
			// THE WATCHDOGS MASTER NOTHING: a timer is armed and fed through its registers.
			"i6300esb" | "tco" | "wdat" => DmaPolicy::None,
			// THE ACPI GATE'S FIXTURE DRIVER: a namespace device's platform row, reached through its window and its
			// node channel.
			"acpi_fixture" => DmaPolicy::None,
			// HID OVER I2C AND A TYPE-C PORT CONTROLLER: child bindings, whose every byte crosses their controller's scoped
			// connection.
			"i2c_hid" | "tcpci" => DmaPolicy::None,
			// THE ACPI POWER SOURCES, THE FAN, THE VIDEO BACKLIGHT AND THE AMBIENT LIGHT SENSOR: every value is a
			// method's result on the node channel.
			"acpi_power" | "acpi_fan" | "acpi_backlight" | "acpi_als" => DmaPolicy::None,
			// THE ACPI BUTTONS, THE LID AND THE TIME AND ALARM DEVICE: `Notify` values and methods on the node channel.
			"acpi_button" | "acpi_tad" => DmaPolicy::None,
			// THE SLEEP GATE'S FIXTURE: shared memory through its BAR, and nothing mastered.
			"sleep_fixture" => DmaPolicy::None,
			// THE ICH9 SMBUS HOST, THE IPMI INTERFACES AND UCSI: registers, an SMBus address and a shared mailbox.
			"smbus_ich9" | "ipmi" | "ucsi_acpi" => DmaPolicy::None,
			_ => DmaPolicy::TrustedUntranslated,
		};
		assert_eq!(*policy, expected, "{name} carries the policy it declares");
	}
	assert!(drivers.iter().any(|(name, _)| *name == "virtio_net"), "the network driver is staged");
	assert!(drivers.iter().any(|(name, policy)| *name == "virtio_net" && *policy == DmaPolicy::IommuRequired), "the refusal demonstration is still the one entry that requires translation");
}

#[test]
// THE CANONICAL FONT DESTINATION IS ADMITTED, AND NOTHING ELSE UNDER IT IS.
//
// `share/fonts` is where the font catalogue reads. What may be staged there is a FACE and the
// DECLARATION beside it, and bounding it by shape is what keeps "install another face" from becoming
// "install anything anywhere under share" - the same rule the syntax descriptors are bounded by, and
// checked here because a validator that admits everything is indistinguishable from no validator.
fn the_font_destination_admits_a_face_and_its_declaration_and_nothing_else() {
	let root = fixture_workspace();
	fs::create_dir_all(root.join("volume/share/fonts")).unwrap();
	let staged = |destination: &str| {
		let source = format!("volume/{destination}");
		format!("[[factory_files]]\nname = \"a-face\"\nkind = \"source\"\nsource = \"{source}\"\ndestination = \"{destination}\"\n")
	};
	for admitted in ["share/fonts/sans.ttf", "share/fonts/sans.ttf.face", "share/fonts/serif.otf", "share/fonts/family.ttc"] {
		let text = format!("{}{}", valid_fixture(), staged(admitted));
		fs::write(root.join(format!("volume/{admitted}")), b"x").unwrap();
		let parsed = Manifest::parse(&text, &root);
		assert!(parsed.is_ok(), "{admitted} is what this destination is for: {:?}", parsed.err().map(|error| error.to_string()));
		fs::remove_file(root.join(format!("volume/{admitted}"))).unwrap();
	}
	for refused in ["share/fonts/notes.txt", "share/fonts/vendor/sans.ttf", "share/anything.ttf", "share/fonts/.face"] {
		let text = format!("{}{}", valid_fixture(), staged(refused));
		let _ = fs::create_dir_all(root.join(format!("volume/{refused}")).parent().unwrap());
		fs::write(root.join(format!("volume/{refused}")), b"x").unwrap();
		let error = Manifest::parse(&text, &root).unwrap_err().to_string();
		assert!(error.contains("factory source files must be"), "{refused} must be refused, got: {error}");
		let _ = fs::remove_file(root.join(format!("volume/{refused}")));
	}
	fs::remove_dir_all(root).unwrap();
}

// A catalogue connection used to carry the whole provider vocabulary because there was no way to
// mint a smaller one. The subset is declared in the row that mints it, and these are the three ways
// that declaration can be wrong.
// A provider with a serve root and a consumer that depends on it, because a factory role mints from
// somebody else's root and the fixture's one service cannot be its own provider.
fn with_role(stanza: &str) -> String {
	format!(
		"{}\n[[services.roles]]\ntag = \"SERVE\"\nkind = \"serve-root\"\nprovider = \"self\"\n\n\
		 [[services]]\nname = \"zz_consumer\"\nprogram = \"tool\"\nrestart = \"escalate\"\n\
		 state_class = \"ephemeral\"\nstate_scope = \"service\"\ndependencies = [\"tool_service\"]\n\n{stanza}",
		valid_fixture()
	)
}

#[test]
// A SUBSET IS A PROPERTY OF A MINTED CONNECTION. Every other role either carries no channel or
// carries one the supervisor copied from somewhere else, so a subset on one would be a word with
// nothing behind it - and worse, one a reader would believe.
fn a_kind_subset_belongs_only_to_a_role_that_mints_a_connection() {
	let root = fixture_workspace();
	let client = with_role("[[services.roles]]\ntag = \"CAT\"\nkind = \"client\"\nprovider = \"tool_service\"\nkinds = [\"block\"]\n");
	let error = Manifest::parse(&client, &root).unwrap_err().to_string();
	assert!(error.contains("only a factory role mints a connection"), "{error}");
	// And the same row as a factory is the ordinary case, with the subset kept.
	let factory = with_role("[[services.roles]]\ntag = \"CAT\"\nkind = \"factory\"\nprovider = \"tool_service\"\nkinds = [\"block\", \"usb-bus\"]\n");
	let manifest = Manifest::parse(&factory, &root).unwrap();
	let role = &manifest.services.values().next_back().expect("the consumer service").roles[0];
	assert_eq!(role.kinds.len(), 2);
	assert_eq!(role.kinds[0].wire(), 1, "block is the vocabulary's first kind");
	assert_eq!(role.kinds[1].wire(), 6);
	// A factory role that names NO kind is the inventory connection, which is a real answer: two
	// consumers read the binding snapshot and open no provider at all.
	let inventory = with_role("[[services.roles]]\ntag = \"CAT\"\nkind = \"factory\"\nprovider = \"tool_service\"\n");
	assert!(Manifest::parse(&inventory, &root).unwrap().services.values().next_back().expect("the consumer service").roles[0].kinds.is_empty());
	fs::remove_dir_all(root).unwrap();
}

#[test]
// A REPEAT IS THE SAME SUBSET AND IS STILL A MISTAKE HERE. The runtime accepts one because refusing
// it would buy nothing; a manifest is written once and read by people, and a row naming a kind twice
// is a row somebody edited without reading.
fn a_kind_named_twice_is_refused_where_the_row_is_written() {
	let root = fixture_workspace();
	let twice = with_role("[[services.roles]]\ntag = \"CAT\"\nkind = \"factory\"\nprovider = \"tool_service\"\nkinds = [\"input\", \"pointer\", \"input\"]\n");
	let error = Manifest::parse(&twice, &root).unwrap_err().to_string();
	assert!(error.contains("is named twice"), "{error}");
	fs::remove_dir_all(root).unwrap();
}

#[test]
// THE BOUND IS THE INTERFACE'S OWN, written where the manifest can check it. It is unreachable with
// ten kinds in the vocabulary and every entry distinct, which is exactly why it is worth having:
// the row that first exceeds it will be written years after the person who set it has stopped
// reading this file.
fn a_minted_connection_names_at_most_the_interfaces_own_bound() {
	let root = fixture_workspace();
	let kinds = core::iter::repeat_n("\"block\"", MAX_ROLE_KINDS + 1).collect::<Vec<_>>().join(", ");
	let over = with_role(&format!("[[services.roles]]\ntag = \"CAT\"\nkind = \"factory\"\nprovider = \"tool_service\"\nkinds = [{kinds}]\n"));
	let error = Manifest::parse(&over, &root).unwrap_err().to_string();
	assert!(error.contains(&format!("may name at most {MAX_ROLE_KINDS} kinds")), "{error}");
	fs::remove_dir_all(root).unwrap();
}

#[test]
// A BUS IS NEVER OPENED WHOLE: no role may be minted a connection that reaches every device on an I2C
// controller or every line of a GPIO controller - DeviceManager scopes each of their connections to one.
fn no_role_names_a_whole_bus() {
	let root = fixture_workspace();
	for (kind, name) in [("i2c-bus", "I2cBus"), ("gpio-lines", "GpioLines")] {
		let role = with_role(&format!("[[services.roles]]\ntag = \"CAT\"\nkind = \"factory\"\nprovider = \"tool_service\"\nkinds = [\"{kind}\"]\n"));
		let error = Manifest::parse(&role, &root).unwrap_err().to_string();
		assert!(error.contains(&format!("no service is minted a connection to a whole {name} controller")), "{error}");
	}
	fs::remove_dir_all(root).unwrap();
}

#[test]
// A FIXTURE'S CONTROL ENDPOINT IS A TEST AUTHORITY, and neither half of the configuration that ships
// may name it: an entry that is not development-only may not publish it, and no role may be minted a
// connection that reaches it - PermissionManager opens it for a probe through a scope its own
// development bootstrap mints.
fn a_fixtures_control_endpoint_stays_out_of_the_shipping_configuration() {
	let root = fixture_workspace();
	let errors = |text: &str| -> String { Manifest::parse(text, &root).err().map(|error| error.to_string()).unwrap_or_default() };
	let driver = |development: bool| -> String { format!("{}\n[[programs]]\nname = \"a_fixture\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/a_fixture.lsexe\"\ndevelopment = {development}\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"none\"\nmatch = [{{ transport = \"plain-pci\", pci-class = 0xff, pci-subclass = 0x00, pci-interface = 0x00 }}]\nprovides = [{{ kind = \"fixture-control\", most = 1 }}]\n", valid_fixture()) };
	assert_eq!(errors(&driver(true)), "", "a development-only fixture may publish its control endpoint");
	assert!(errors(&driver(false)).contains("only a development-only driver may publish a fixture's control endpoint"), "{}", errors(&driver(false)));
	let role = with_role("[[services.roles]]\ntag = \"CAT\"\nkind = \"factory\"\nprovider = \"tool_service\"\nkinds = [\"fixture-control\"]\n");
	assert!(errors(&role).contains("no service is minted a connection that reaches a fixture's control endpoint"), "{}", errors(&role));
	fs::remove_dir_all(root).unwrap();
}

#[test]
// THE CATALOGUE'S CLIENTS, ADDED UP ACROSS THE WHOLE MANIFEST. Every role minting a connection from one
// of DeviceManager's catalogue roots holds a slot - two at worst for a service a restart replaces, since
// the replacement is minted before the manager has seen the old channel close, and one for a service
// that is never replaced - and the sum, with what the manager mints for itself, has to fit the one
// table. The numbers are derived from the bound, so the test says whether the two constants agree
// rather than what they were when it was written.
fn the_manifests_catalogue_connections_fit_the_catalogues_client_table() {
	let root = fixture_workspace();
	let manifest = |restart: &str, consumers: usize| -> String {
		let mut text = format!("{}\n[[services]]\nname = \"device_manager\"\nprogram = \"tool\"\nrestart = \"escalate\"\nstate_class = \"ephemeral\"\nstate_scope = \"service\"\ndependencies = []\n\n[[services.roles]]\ntag = \"SERVE\"\nkind = \"serve-root\"\nprovider = \"self\"\ninterface = \"liber:device@1/provider-catalogue\"\n", valid_fixture());
		for at in 0..consumers {
			text.push_str(&format!("\n[[services]]\nname = \"consumer_{at:02}\"\nprogram = \"tool\"\nrestart = \"{restart}\"\nstate_class = \"ephemeral\"\nstate_scope = \"service\"\ndependencies = [\"device_manager\"]\n\n[[services.roles]]\ntag = \"CATALOGUE\"\nkind = \"factory\"\nprovider = \"device_manager\"\nsource = \"SERVE\"\ninterface = \"liber:device@1/provider-catalogue\"\nkinds = [\"block\"]\n"));
		}
		text
	};
	for (restart, slots) in [("transparent", 2), ("escalate", 1)] {
		let fits = (MAX_CATALOGUE_CLIENTS - CATALOGUE_CLIENTS_UNDECLARED) / slots;
		let at_the_bound = Manifest::parse(&manifest(restart, fits), &root).err().map(|error| error.to_string()).unwrap_or_default();
		assert!(!at_the_bound.contains("client slots"), "{fits} minting roles of `{restart}` services fit the table: {at_the_bound}");
		let over = Manifest::parse(&manifest(restart, fits + 1), &root).err().map(|error| error.to_string()).unwrap_or_default();
		assert!(over.contains(&format!("the catalogue has {MAX_CATALOGUE_CLIENTS}")), "one `{restart}` role more does not: {over}");
	}
	fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_platform_rule_names_one_id_and_nothing_pci() {
	let root = fixture_workspace();
	let errors = |text: &str| -> String { Manifest::parse(text, &root).err().map(|error| error.to_string()).unwrap_or_default() };
	let with = |rule: &str| -> String { format!("{}\n[[programs]]\nname = \"a_driver\"\nowner = \"tool\"\nrole = \"driver\"\nlinkage = \"static\"\nstage = \"volume\"\ndestination = \"drivers/a_driver.lsexe\"\n\n[programs.driver]\nlifecycle = \"controller\"\ndma = \"none\"\nmatch = [{{ {rule} }}]\n", valid_fixture()) };

	// The shapes it is for: a table, an ACPI hardware id and a tree `compatible`, each alone.
	for rule in ["transport = \"platform\", table = \"TPM2\"", "transport = \"platform\", hid = \"MSFT0101\"", "transport = \"platform\", compatible = \"tcg,tpm-tis-mmio\""] {
		assert_eq!(errors(&with(rule)), "", "{rule} validates");
	}
	let manifest = Manifest::parse(&with("transport = \"platform\", compatible = \"tcg,tpm-tis-mmio\""), &root).expect("a platform rule parses");
	let driver = manifest.programs.values().find_map(|program| program.driver.as_ref().filter(|_| program.name.as_str() == "a_driver")).expect("the driver");
	let predicate = driver.rules[0].platform.expect("its platform id");
	assert_eq!((driver.rules[0].transport, predicate.kind, predicate.text()), (Some(TRANSPORT_PLATFORM), PLATFORM_ID_COMPATIBLE, "tcg,tpm-tis-mmio"));

	// Two ids in one rule: a rule is a conjunction, and a device need not answer to both.
	let two = with("transport = \"platform\", hid = \"MSFT0101\", table = \"TPM2\"");
	assert!(errors(&two).contains("exactly one id"), "{}", errors(&two));
	// None at all.
	let bare = with("transport = \"platform\"");
	assert!(errors(&bare).contains("exactly one id"), "{}", errors(&bare));
	// A PCI predicate beside one: the device is on no PCI bus.
	let mixed = with("transport = \"platform\", hid = \"PNP0501\", pci-class = 7");
	assert!(errors(&mixed).contains("not a PCI function"), "{}", errors(&mixed));
	// An id without the transport that gives it meaning.
	let loose = with("compatible = \"arm,pl011\"");
	assert!(errors(&loose).contains("transport = \"platform\""), "{}", errors(&loose));
	// An id the kernel's rows could never carry.
	let long = with(&format!("transport = \"platform\", compatible = \"{}\"", "x".repeat(47)));
	assert!(errors(&long).contains("printable characters"), "{}", errors(&long));
	// And a transport this system does not discover is still a parse failure, not a rule.
	assert!(!errors(&with("transport = \"isa\", hid = \"PNP0501\"")).is_empty());
}

#[test]
fn two_platform_rules_overlap_when_they_name_the_same_id() {
	let rule = |kind: u8, text: &str| MatchRule {
		transport: Some(TRANSPORT_PLATFORM),
		platform: Some({
			let mut buffer = [0u8; PLATFORM_ID_TEXT];
			buffer[..text.len()].copy_from_slice(text.as_bytes());
			PlatformPredicate { kind, len: text.len() as u8, text: buffer }
		}),
		..MatchRule::default()
	};
	assert!(rule(PLATFORM_ID_HID, "PNP0501").overlaps(rule(PLATFORM_ID_HID, "PNP0501")));
	assert!(!rule(PLATFORM_ID_HID, "PNP0501").overlaps(rule(PLATFORM_ID_HID, "PNP0500")));
	assert!(!rule(PLATFORM_ID_HID, "PNP0501").overlaps(rule(PLATFORM_ID_CID, "PNP0501")), "a kind is part of an id");
	let pci = MatchRule { transport: Some(TRANSPORT_VIRTIO_PCI), virtio_type: Some(2), ..MatchRule::default() };
	assert!(!rule(PLATFORM_ID_TABLE, "TPM2").overlaps(pci), "a platform rule and a PCI rule differ on the transport");
	assert_eq!(serde_json::to_string(&rule(PLATFORM_ID_TABLE, "TPM2").platform).unwrap(), "{\"table\":\"TPM2\"}");
}

#[test]
// A NOTICE IS DECLARED ONCE, AND IT REACHES THE SUPERVISOR AS BITS: the orderly shutdown's `prepare` goes to exactly
// the rows that declare it, so the generated table is what decides who is told.
fn a_service_notice_is_declared_once_and_generated_as_its_bits() {
	let root = fixture_workspace();
	let declared = valid_fixture().replace("dependencies = []\n", "dependencies = []\nnotices = [\"shutdown\", \"sleep\"]\n");
	let manifest = Manifest::parse(&declared, &root).expect("a row declaring both notices is valid");
	assert_eq!(manifest.services.values().next().map(|service| service.notices.clone()), Some(vec![Notice::Shutdown, Notice::Sleep]));
	assert!(service_manifest_source(&manifest).contains("restart: Restart::Escalate, notices: 3, deps: &[]"), "{}", service_manifest_source(&manifest));
	let twice = valid_fixture().replace("dependencies = []\n", "dependencies = []\nnotices = [\"shutdown\", \"shutdown\"]\n");
	let error = Manifest::parse(&twice, &root).unwrap_err().to_string();
	assert!(error.contains("services.tool_service.notices") && error.contains("named twice"), "{error}");
	let unknown = valid_fixture().replace("dependencies = []\n", "dependencies = []\nnotices = [\"hibernate\"]\n");
	assert!(Manifest::parse(&unknown, &root).is_err(), "a notice nobody sends is refused");
	let plain = Manifest::parse(valid_fixture(), &root).expect("the fixture");
	assert!(service_manifest_source(&plain).contains("notices: 0,"), "a row declaring none is told nothing");
	// THE WATCHDOG SERVICE IS TOLD BOTH, in the production manifest.
	let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
	let production = Manifest::load_workspace(&workspace).expect("the production manifest must validate");
	let row = service_manifest_source(&production).lines().find(|line| line.contains("name: b\"watchdog_service\"")).map(String::from).unwrap_or_default();
	assert!(row.contains("notices: 3,"), "{row}");
	let _ = fs::remove_dir_all(root);
}

// A DECLARED LICENCE IS A REVIEWED ONE. The two row kinds that may carry somebody else's licence - a
// foreign library and an audit-produced program - used to be checked for the SPELLING of an
// identifier and nothing else, so a row carrying a reciprocal licence built, staged that licence into
// its identity record and launched. The list is the one the dependency gate holds vendored sources to.
#[test]
fn a_declared_licence_must_be_in_the_reviewed_set() {
	let root = fixture_workspace();
	fs::create_dir_all(root.join("user/libs/foreign/probe")).unwrap();
	fs::write(root.join("user/libs/foreign/probe/probe.c"), "int probe(void) { return 0; }\n").unwrap();
	let foreign = |licence: &str| format!("{}\n[[sources]]\nowner = \"probe\"\npath = \"user/libs/foreign/probe\"\nproducer = \"foreign\"\n\n[[libraries]]\nname = \"probe\"\nowner = \"probe\"\ndestination = \"lib/foreign/probe.lslib\"\nobjects = [\"probe.c\"]\n{licence}", valid_fixture());
	// THE PROJECT'S OWN TERM, by default and by name, and a reviewed upstream term.
	Manifest::parse(&foreign(""), &root).expect("a foreign row this tree wrote is carried under the project licence");
	Manifest::parse(&foreign("licence = \"project\"\n"), &root).expect("and may say so");
	Manifest::parse(&foreign("licence = \"Apache-2.0\"\n"), &root).expect("a reviewed upstream licence");
	// AN UNREVIEWED ONE IS REFUSED, and so is one that merely starts like a reviewed one.
	for unreviewed in ["GPL-3.0-only", "BSD-4-Clause"] {
		let error = Manifest::parse(&foreign(&format!("licence = \"{unreviewed}\"\n")), &root).unwrap_err().to_string();
		assert!(error.contains("libraries.probe.licence") && error.contains(&format!("{unreviewed} is not in the reviewed permissive set")), "{error}");
	}

	// THE AUDIT-PRODUCED PROGRAM, the other row kind that may declare one.
	let audit = |licence: &str| format!("{}\n[[programs]]\nname = \"quarantine\"\nowner = \"tool\"\nrole = \"probe\"\nlinkage = \"dynamic\"\nstage = \"volume\"\ndestination = \"libexec/quarantine.lsexe\"\nproducer = \"audit\"\ndevelopment = true\n{licence}", valid_fixture());
	Manifest::parse(&audit("licence = \"Apache-2.0\"\n"), &root).expect("a quarantine program linking a reviewed upstream");
	let error = Manifest::parse(&audit("licence = \"GPL-3.0-only\"\n"), &root).unwrap_err().to_string();
	assert!(error.contains("programs.quarantine.licence") && error.contains("GPL-3.0-only is not in the reviewed permissive set"), "{error}");
	fs::remove_dir_all(root).unwrap();
}

// ONE LIST, NOT TWO THAT AGREE TODAY. The dependency gate reads the file this crate compiles in, by
// that path, and the entries are the same lines either way.
#[test]
fn the_reviewed_set_is_the_file_the_dependency_gate_reads() {
	let tools = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
	let gate = fs::read_to_string(tools.join("check-dependency-policy.sh")).unwrap();
	assert!(gate.contains("src/tools/system-manifest/src/reviewed-licences.txt"), "the dependency gate holds vendored sources to some other list");
	assert!(!gate.contains("allowed=(Unlicense"), "the dependency gate still carries a list of its own");
	let entries = reviewed_licences().collect::<Vec<_>>();
	assert!(entries.contains(&"Apache-2.0") && entries.contains(&"Unlicense"), "{entries:?}");
	assert!(entries.iter().all(|entry| !entry.starts_with('#') && !entry.is_empty() && entry.trim() == *entry), "{entries:?}");
}

#[test]
// THE FONT CATALOGUE'S TWO ROOTS STAY APART. A text client reads faces; forcing a full directory read, digest and
// metadata pass is the operator's alone, and the catalogue tells the two apart only by the root a request arrives on.
// So PermissionManager's `FONT` is a client of the catalogue's `SERVE` root and its `FONTADMIN` of the seeded `ADMIN`
// root, and those are two different serve roots speaking two different interfaces.
fn the_font_grants_resolve_to_different_serve_roots() {
	let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
	let manifest = Manifest::load_workspace(&workspace).expect("the production manifest must validate");
	let service = |name: &str| manifest.services.values().find(|service| service.name.as_str() == name).unwrap_or_else(|| panic!("no {name} service"));
	let catalogue = service("font_catalogue");
	let root = |tag: &str| catalogue.roles.iter().find(|role| role.kind == RoleKind::ServeRoot && role.tag.as_str() == tag).unwrap_or_else(|| panic!("the catalogue serves no {tag} root"));
	assert_eq!(root("SERVE").interface, "liber:font@1/font-catalogue");
	assert_eq!(root("ADMIN").interface, "liber:font@1/font-catalogue-admin");
	let permission = service("permission_manager");
	let grant = |tag: &str| permission.roles.iter().find(|role| role.tag.as_str() == tag).unwrap_or_else(|| panic!("PermissionManager holds no {tag}"));
	let (font, admin) = (grant("FONT"), grant("FONTADMIN"));
	assert_eq!((font.provider.as_str(), font.source.as_str(), font.interface.as_str()), ("font_catalogue", "SERVE", "liber:font@1/font-catalogue"));
	assert_eq!((admin.provider.as_str(), admin.source.as_str(), admin.interface.as_str()), ("font_catalogue", "ADMIN", "liber:font@1/font-catalogue-admin"));
	assert_ne!(font.source, admin.source, "the reading grant and the operator's resolve to different serve roots");
}
