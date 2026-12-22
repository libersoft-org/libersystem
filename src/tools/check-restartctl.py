#!/usr/bin/env python3
"""`restartctl` as it is launched, on the host: PermissionManager's own code fetches its four grants from a supervisor, the
real program runs on what it was handed, and the devices come through the real DeviceService.

NOTHING OF THE THREE IS COPIED BY HAND. Each is compiled from its source against the kernel ServiceManager is tested on, so
a grant under the wrong tag, a missing service that takes the next grant's place, a list that outgrows a buffer on its way
and a handle left behind by a launch that did not go on are all found here."""
from importlib import util
from pathlib import Path
import os
import re
import subprocess
import sys
import tempfile
import tomllib

HERE = Path(__file__).with_name("restartctl")
spec = util.spec_from_file_location("supervision", Path(__file__).with_name("check-service-supervision.py"))
supervision = util.module_from_spec(spec)
spec.loader.exec_module(supervision)
SRC = supervision.SRC
CORE = SRC / "user/services/core/src"
TOOL = SRC / "user/apps/tools/src"

CLIENTS = "".join(f'{domain}-client{part} = {{ path = "../../libs/clients/{domain}-client{part}" }}\n' for domain in ("config", "device", "observability") for part in ("", "-provider"))
CARGO = supervision.CARGO.replace('name = "supervision"\npath = "src/service_manager.rs"', 'name = "restartctl"\npath = "src/main.rs"').replace("driver-binding = ", CLIENTS + "driver-binding = ").replace('proto = { path = "../../../proto" }', 'proto = { path = "../../../proto", features = ["channel-client-impl"] }')

MAIN = """#![allow(dead_code, unused_imports)]
extern crate alloc;
extern crate config_client_provider;
extern crate device_client_provider;
extern crate observability_client_provider;

const SERVICES: &[&str] = &{services};
const DRIVERS: &[&str] = &{drivers};
const LONGEST_DRIVER: usize = {longest};
// How many devices DeviceManager holds.
const NODES: usize = {nodes};

mod device_service;
mod manager;
mod tool;
#[path = "{here}/json.rs"]
mod json;
#[path = "{kernel}"]
mod kernel;
#[path = "{here}/machine.rs"]
mod machine;
#[path = "{here}/tests.rs"]
mod tests;
#[path = "{here}/world.rs"]
mod world;
"""

# WHAT `restart_grants` IS A PART OF: as much of PermissionManager as it uses.
MANAGER = """use alloc::string::String;
use alloc::vec::Vec;
use ipc_client::ChannelTransport;
use proto::system::{{Capability, config}};
use rt::*;
use services::capability_names::*;

#[path = "permission_manager/restart_grants.rs"]
mod restart_grants;

{items}

/// Every grant of the program's manifest, in the order they are delivered in: whether each came with what it names, up to
/// one the launch has to be given up for.
pub fn deliver(manager_side: u64, broker: u64) -> (Vec<(Capability, bool)>, Option<String>) {{
	assert!(restart_grants::applies_to("restartctl"));
	let granted: &[Capability] = &[{granted}];
	let mut handed = Vec::new();
	for cap in VOCABULARY.into_iter().filter(|cap| granted.contains(cap)) {{
		handed.push((cap, match restart_grants::hand(manager_side, broker, cap) {{
			restart_grants::Handed::Over => true,
			restart_grants::Handed::Empty(_) => false,
			restart_grants::Handed::Refused(why) => return (handed, Some(alloc::format!("{{cap:?}}: {{why}}"))),
		}}));
	}}
	(handed, None)
}}
"""


def item(source, start):
    begin = source.index(start)
    depth, end = 1, source.index("{", begin) + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    return source[begin:end]


def found(pattern, text, what):
    match = re.search(pattern, text, re.S | re.M)
    if match is None:
        raise SystemExit(f"restartctl: {what} is not where it was")
    return match


def texts(mutation=None):
    """Every file of the test program by its name under `src`."""
    manifest = tomllib.loads((SRC / "user/services/manifest.toml").read_text())
    services = [service["name"] for service in manifest["services"]]
    drivers = [program["name"].removeprefix("driver.") for program in manifest["programs"] if program.get("role") == "driver"]
    sources = {"tool.rs": TOOL / "restartctl.rs", "restartctl/command.rs": TOOL / "restartctl/command.rs", "restartctl/report.rs": TOOL / "restartctl/report.rs", "device_service.rs": CORE / "device_service.rs", "device_service/device_reply.rs": CORE / "device_reply.rs", "permission_manager/restart_grants.rs": CORE / "permission_manager/restart_grants.rs"}
    made = {name: path.read_text() for name, path in sources.items()}
    if mutation:
        _, file, old, new, _ = mutation
        made[file] = supervision.replaced(made[file], old, new)
    for name in ("tool.rs", "device_service.rs"):
        for gone in ("#![no_std]\n", "#![no_main]\n", "#[unsafe(no_mangle)]\n"):
            made[name] = supervision.replaced(made[name], gone, "")
    manager = (CORE / "permission_manager.rs").read_text()
    nodes = found(r"^const MAX_NODES_IN_FLIGHT: usize = abi::MAX_WAIT_HANDLES / (\d+);$", (CORE / "device_manager.rs").read_text(), "how many devices DeviceManager holds").group(1)
    items = [found(rf"^(pub )?const {name}: [^;]*;$", manager, name).group(0) for name in ("GRANT_RIGHTS", "CAP_HOST_SHARE")]
    items += [found(r"^const VOCABULARY: \[Capability; \d+\] = \[.*?^\];$", manager, "the vocabulary").group(0)]
    items += [item(manager, f"fn {name}(") for name in ("tag_for", "hand_over", "config_is_read_only")]
    granted = found(r'b"restartctl" => Some\(granted\("restartctl", alloc::vec!\[([^\]]*)\]\)\)', manager, "restartctl's manifest").group(1)
    made["manager.rs"] = MANAGER.format(items="\n\n".join(items), granted=granted)
    listed = lambda names: "[" + ", ".join(f'"{name}"' for name in names) + "]"
    made["main.rs"] = MAIN.format(services=listed(services), drivers=listed(drivers), longest=max(map(len, drivers)), nodes=f"abi::MAX_WAIT_HANDLES / {nodes}", here=HERE, kernel=supervision.HERE / "kernel.rs")
    return made


def put(core, mutation=None):
    for name, text in texts(mutation).items():
        path = core / "src" / name
        path.parent.mkdir(exist_ok=True)
        if not path.exists() or path.read_text() != text:
            path.write_text(text)


# WHAT EACH SCENARIO IS THERE TO CATCH.
MUTATIONS = [
    ("a missing service has no message of its own", "permission_manager/restart_grants.rs", "return if hand_over(manager_side, tag_for(cap), 0) { Handed::Empty(reason) } else { Handed::Refused(\"its tag could not be delivered\") };", "return Handed::Empty(reason);", "what_is_down_is_said_and_the_rest_is_shown"),
    ("a refusal is taken for a service that is down", "permission_manager/restart_grants.rs", '(b"DENIED", 0) => Answer::Refused("the supervisor denies it"),', '(b"DENIED", 0) => Answer::Down,', "a_launch_goes_on_only_with_what_it_was_granted"),
    ("the settings are handed over unsealed", "permission_manager/restart_grants.rs", "if cap == Capability::Config && config_is_read_only(COMPONENT)", "if false && config_is_read_only(COMPONENT)", "stored_records_are_shown_as_they_are"),
    ("an answer that is not one leaves its handle open", "permission_manager/restart_grants.rs", "\t\t\tif handle != 0 {\n\t\t\t\tclose(handle);\n\t\t\t}\n", "\t\t\tlet _ = handle;\n", "a_launch_goes_on_only_with_what_it_was_granted"),
    ("a connection that cannot be sealed is left open", "permission_manager/restart_grants.rs", '\t\tclose(connection);\n\t\treturn Handed::Refused("the connection could not be made read-only");', '\t\treturn Handed::Refused("the connection could not be made read-only");', "a_launch_goes_on_only_with_what_it_was_granted"),
    ("DeviceService answers from a page", "device_service.rs", "alloc::vec![0u8; device_reply::DEVICE_REPLY_BYTES]", "alloc::vec![0u8; 4096]", "a_list_past_a_page_is_shown_whole"),
    ("no way to the devices is no devices", "device_service.rs", "return Err(Error::Closed);", "return Ok(Vec::new());", "no_devices_and_no_answer_are_told_apart"),
    ("a missing grant ends the tool", "tool.rs", 'recv_tagged(bootstrap, &mut buf, b"DEVICE").unwrap_or(0)', 'recv_tagged(bootstrap, &mut buf, b"DEVICE").unwrap_or_else(|| exit())', "what_is_down_is_said_and_the_rest_is_shown"),
    ("settings that cannot be read are shown as none", "tool.rs", 'return Err(String::from("ConfigService is down"));', "return Ok(Vec::new());", "what_is_down_is_said_and_the_rest_is_shown"),
    ("a retry has no time in the listing", "restartctl/report.rs", 'out.push_str(&format!(", the next in {due} ms"));', "let _ = due;", "every_device_of_the_largest_machine_is_shown"),
    ("a set without a target is for the services", "restartctl/command.rs", '_ => return Err(String::from("set: whose settings - --services, --drivers, --service NAME or --driver NAME")),', "_ => (Target::Services, words),", "a_change_goes_to_the_supervisor_as_it_was_typed"),
]


def main():
    wanted = sys.argv[1:]
    kept = os.environ.get("RESTARTCTL_WORK")
    with tempfile.TemporaryDirectory() as made:
        work = Path(kept) if kept else Path(made)
        core = work / "tree/src/user/services/core"
        if not core.exists():
            supervision.lay_out(work / "tree")
        (core / "Cargo.toml").write_text(CARGO)
        supervision.exercise("restartctl", "restartctl", core, work / "target", put, MUTATIONS, wanted)


if __name__ == "__main__":
    main()
