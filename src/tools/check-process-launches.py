#!/usr/bin/env python3
"""ProcessService as ServiceManager asks it for a program, on the host: the real service behind the real dispatcher, in front
of a volume and a kernel that refuse on command.

WHETHER A FAILED START IS TRIED AGAIN is decided from what this service answers, and what a failed launch leaves behind adds
up with every retry. So every step of a launch is failed here once - the file, the image, its identity record, the libraries
and theirs, the Domain, the process, its thread and the record of it - and after each the answer has the class it must have
and nothing is left of the launch."""
from importlib import util
from pathlib import Path
import os
import subprocess
import sys
import tempfile

HERE = Path(__file__).with_name("process-launches")
spec = util.spec_from_file_location("supervision", Path(__file__).with_name("check-service-supervision.py"))
supervision = util.module_from_spec(spec)
spec.loader.exec_module(supervision)
SERVICE = supervision.SRC / "user/services/core/src/process_service.rs"
MACHINE = Path(__file__).with_name("restartctl") / "machine.rs"

CARGO = supervision.CARGO.replace('name = "supervision"\npath = "src/service_manager.rs"', 'name = "launches"\npath = "src/main.rs"').replace("driver-binding = ", 'bootproto = { path = "../../../boot/protocol" }\ndriver-binding = ')

MAIN = f"""#![allow(dead_code)]
extern crate alloc;

#[path = "{HERE}/images.rs"]
mod images;
#[path = "{supervision.HERE}/kernel.rs"]
mod kernel;
#[path = "{MACHINE}"]
mod machine;
mod process_service;
#[path = "{HERE}/tests.rs"]
mod tests;
"""


def put(core, mutation=None):
    text = SERVICE.read_text()
    if mutation:
        text = supervision.replaced(text, mutation[1], mutation[2])
    for gone in ("#![no_std]\n", "#![no_main]\n", "#[unsafe(no_mangle)]\n"):
        text = supervision.replaced(text, gone, "")
    for name, wanted in (("process_service.rs", text), ("main.rs", MAIN)):
        path = core / "src" / name
        if not path.exists() or path.read_text() != wanted:
            path.write_text(wanted)


# WHAT EACH SCENARIO IS THERE TO CATCH.
MUTATIONS = [
    ("an empty file is left open", "\t\t\tif mapped.is_err() {\n\t\t\t\tclose(result.file);\n\t\t\t}\n", "", "what_is_wrong_with_the_program_is_permanent"),
    ("no memory to read a program is a bad program", "MappedFile { handle: result.file, address, len }).ok_or(Error::Again)", "MappedFile { handle: result.file, address, len }).ok_or(Error::Invalid)", "what_the_machine_had_no_room_for_may_pass"),
    ("an answer that cannot be read is a missing file", "client.open(&OpenOpts { path, write: false, create: false }).ok_or(Error::Closed)??", "client.open(&OpenOpts { path, write: false, create: false }).ok_or(Error::NotFound)??", "a_volume_that_goes_is_no_missing_program"),
    ("a library that cannot be read is not there", "\t\t\t\t\t\tprint(path.as_bytes());\n\t\t\t\t\t\tprint(b\"\\n\");\n\t\t\t\t\t\treturn Err(error);", "\t\t\t\t\t\tprint(path.as_bytes());\n\t\t\t\t\t\tprint(b\"\\n\");\n\t\t\t\t\t\treturn Err(Error::NotFound);", "what_the_machine_had_no_room_for_may_pass"),
    ("the last candidate's refusal is the answer", "Err(error) => refused = weightier(refused, error),\n\t\t\t}\n\t\t}\n\t\tErr(refused)", "Err(_) => refused = Error::NotFound,\n\t\t\t}\n\t\t}\n\t\tErr(refused)", "what_the_machine_had_no_room_for_may_pass"),
    ("the program's channel is kept when it could not be loaded", "\t\t\tfor handle in [bootstrap, domain] {", "\t\t\tfor handle in [domain] {", "what_is_wrong_with_the_program_is_permanent"),
    ("the program's channel is kept when it has no Domain", "\t\tlet domain = self.limited_domain(&limits).inspect_err(|_| {\n\t\t\tif bootstrap != 0 {", "\t\tlet domain = self.limited_domain(&limits).inspect_err(|_| {\n\t\t\tif false {", "what_the_machine_had_no_room_for_may_pass"),
    ("a launch nobody can observe is recorded", "if observer <= 0 && self.supervised {", "if false {", "what_the_machine_had_no_room_for_may_pass"),
    ("a process without its libraries is kept", 'refused(b"a library in its closure could not be mapped into it");\n\t\t\tclose(process);', 'refused(b"a library in its closure could not be mapped into it");', "what_the_machine_had_no_room_for_may_pass"),
    ("every client is told why", "if self.supervised { error } else { Error::NotFound }", "error", "a_client_hears_that_the_program_is_not_there"),
    ("a launch outlives whoever asked for it", "\t\t\tprocs.abandon_prepared_of(chan);\n", "", "a_launch_that_is_given_up_never_runs"),
]


def main():
    wanted = sys.argv[1:]
    kept = os.environ.get("PROCESS_LAUNCHES_WORK")
    with tempfile.TemporaryDirectory() as made:
        work = Path(kept) if kept else Path(made)
        core = work / "tree/src/user/services/core"
        if not core.exists():
            supervision.lay_out(work / "tree")
        (core / "Cargo.toml").write_text(CARGO)
        supervision.exercise("process-launches", "launches", core, work / "target", put, MUTATIONS, wanted)


if __name__ == "__main__":
    main()
