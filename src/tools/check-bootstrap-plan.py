#!/usr/bin/env python3
# What ServiceManager does BY NAME and what the manifest declares must say the same thing.
#
# A service's bootstrap is its row in `services/manifest.toml`: which roles, in which order, from whom. ServiceManager sends
# them from that row at every start, first or not, and `service_manager/roles.rs` names the few a row cannot say enough
# about - a privilege from the boot chain, a disk, a directory nobody else may open. Those names, the list of starts that
# cannot be made twice, the roots a name is resolved to and every root taken from the table are second statements of facts
# the manifest holds, and nothing in the compiler joins them: a role renamed in one place alone is sent empty, and a service
# that is started twice with what it can be given once comes up with nothing.
#
# So they are compared:
#   - every role `roles.rs` names is one its service declares, and every role only the boot chain can fill is named there;
#   - `ONE_SHOT` is exactly the services that are given something once: an exclusive role, or an end or handle taken for good;
#   - none of those is one the manifest says comes back after a crash;
#   - every kept root spoken of by name is a serve root of the service it is said to be of, in a slot the table has.
import os
import re
import sys
import tomllib

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
program = os.path.join(root, "user", "services", "core", "src")


def read(*parts):
	with open(os.path.join(*parts), encoding="utf-8") as file:
		# WITHOUT ITS COMMENTS, which speak of names and are not where anything is said.
		return re.sub(r"(?m)^\s*//.*$", "", file.read())


supervisor = read(program, "service_manager.rs")
modules = {name: read(program, "service_manager", name) for name in sorted(os.listdir(os.path.join(program, "service_manager")))}
roles, stop, broker = modules["roles.rs"], modules["stop.rs"], modules["broker.rs"]
everything = "\n".join([supervisor, *modules.values()])
constants = {}
for text in (read(root, "user", "runtime", "rt", "src", "lib.rs"), read(program, "capability_names.rs"), everything):
	constants.update(re.findall(r'const (\w+): &\[u8\] = b"(\w+)";', text))
with open(os.path.join(root, "user", "services", "manifest.toml"), "rb") as file:
	services = {service["name"]: service for service in tomllib.load(file)["services"]}

problems = []


def body(source, function):
	found = re.search(rf"\n(\t*)(?:pub(?:\(super\))? )?fn {function}\(.*?\n\1\}}", source, re.S)
	if not found:
		sys.exit(f"check-bootstrap-plan: cannot find {function}")
	return found.group(0)


def named(token):
	token = token.strip()
	literal = re.fullmatch(r'b"(\w+)"', token)
	if literal:
		return literal.group(1)
	if token in constants:
		return constants[token]
	# THE BUILD WRITES ONE CONSTANT FOR EACH TAG A ROW DECLARES, under this name.
	if token.startswith("ROLE_"):
		return token.removeprefix("ROLE_")
	sys.exit(f"check-bootstrap-plan: cannot tell what {token} names")


def declared(service, tag, kind=None):
	return next((role for role in services.get(service, {}).get("roles", []) if role["tag"] == tag and kind in (None, role["kind"])), None)


# THE ARMS OF ONE `match`, each its pattern and what it does: from one pattern at the match's own depth to the next.
def arms(source, pattern):
	starts = list(re.finditer(pattern, source, re.M))
	return [(start.groups(), source[start.end() : following.start() if following else len(source)]) for start, following in zip(starts, [*starts[1:], None])]


# ---- the roles named by service --------------------------------------------------------

TOKEN = r'(?:b"\w+"|[A-Z]\w+)'
ONE_OF = rf"{TOKEN}(?: \| {TOKEN})*"
spoken = []
fill_named = body(roles, "fill_named")
for (names, tags), does in arms(fill_named, rf"^\t\t\t\(({ONE_OF}), ({ONE_OF}|_)\) => "):
	# A WHOLE SERVICE HANDED TO ANOTHER FUNCTION is read there.
	if tags == "_":
		continue
	spoken += [(named(name), named(tag), does) for name in names.split(" | ") for tag in tags.split(" | ")]
shared = re.search(rf"if matches!\(MANIFEST\[idx\]\.name, ({ONE_OF})\) \{{(.*?)\n\t\t\}}", fill_named, re.S)
if not shared:
	sys.exit("check-bootstrap-plan: cannot find what the two power services are given")
for (tag,), does in arms(shared.group(2), rf"^\t\t\t\t({TOKEN}) => "):
	# EACH OF THE TWO DECLARES THE ONES IT HAS, and at least one of them each of these.
	holders = [name for name in map(named, shared.group(1).split(" | ")) if declared(name, named(tag))]
	if not holders:
		problems.append(f"{named(tag)} is given to {shared.group(1)}, and neither declares it")
	spoken += [(name, named(tag), does) for name in holders]
for function, service in (("fill_graph", "system_graph_service"), ("fill_permissions", "permission_manager")):
	spoken += [(service, named(tag), does) for (tags,), does in arms(body(roles, function), rf"^\t\t\t({ONE_OF}) => ") for tag in tags.split(" | ")]
if len(spoken) < 60:
	sys.exit(f"check-bootstrap-plan: read {len(spoken)} named roles, and there are more than that")
for service, tag, _ in spoken:
	if not declared(service, tag):
		problems.append(f"{service}: roles.rs fills {tag}, and its row declares no such role")

# WHAT NOBODY IN THE SERVICE GRAPH CAN GIVE has to be filled by name: the plan alone would send its tag with nothing.
by_name = {(service, tag) for service, tag, _ in spoken}
for service, row in services.items():
	for role in row.get("roles", []):
		if role["kind"] in ("privilege", "device") and (service, role["tag"]) not in by_name:
			problems.append(f"{service}: {role['tag']} comes from the boot chain, and roles.rs does not name it")

# ---- what is given once ------------------------------------------------------------------


def gives_up(does):
	called = "".join(body(roles, function) for function in re.findall(r"self\.(\w+)\(", does) if re.search(rf"fn {function}\(", roles))
	return "take_end_of(" in does + called or "mem::take(" in does + called


given_once = {service for service, _, does in spoken if gives_up(does)}
given_once |= {service for service, row in services.items() if any(role.get("exclusive") for role in row.get("roles", []))}
listed = re.search(r"const ONE_SHOT: \[&\[u8\]; \d+\] = \[(.*?)\];", stop, re.S)
if not listed:
	sys.exit("check-bootstrap-plan: cannot find ONE_SHOT")
one_shot = {named(name) for name in listed.group(1).split(",")}
problems += [f"{name}: it is given something once, and ONE_SHOT does not have it" for name in sorted(given_once - one_shot)]
problems += [f"{name}: ONE_SHOT has it, and nothing it is given is given once" for name in sorted(one_shot - given_once)]
transparent = {name for name, row in services.items() if row.get("restart") == "transparent"}
problems += [f"{name}: the manifest says it comes back after a crash, and its start cannot be made twice" for name in sorted(transparent & one_shot)]

# ---- the roots by name --------------------------------------------------------------------

most = int(re.search(r"const MAX_ROLES: usize = (\d+);", supervisor).group(1))
for service, row in services.items():
	problems += [f"{service}: {role['tag']} is its role number {slot}, and the table of kept roots ends at {most}" for slot, role in enumerate(row.get("roles", [])) if role["kind"] == "serve-root" and slot >= most]
roots = {(named(service), named(tag)) for service, tag in re.findall(rf'end_of\((b"\w+"), ({TOKEN})\)', everything)}
resolved = {(named(service), named(tag)) for service, tag in re.findall(rf'=> \((b"\w+"), ({TOKEN})\)', body(broker, "provider_of"))}
if len(roots) < 20 or len(resolved) < 20:
	sys.exit(f"check-bootstrap-plan: read {len(roots)} roots and {len(resolved)} resolved names, and there are more than that")
for service, tag in sorted(roots | resolved):
	if not declared(service, tag, "serve-root"):
		problems.append(f"{service}: its root {tag} is spoken of, and its row declares no such serve root")
providers = body(broker, "provider_of") + body(broker, "ask_resolve")
for name in sorted(set(re.findall(r"\bCAP_\w+", body(broker, "cap_grants")))):
	if not re.search(rf"\b{name}\b", providers):
		problems.append(f"{name}: it may be resolved, and nobody is said to provide it")

for problem in problems:
	print(problem, file=sys.stderr)
if problems:
	sys.exit(f"check-bootstrap-plan: {len(problems)} disagreement(s) between ServiceManager and the manifest")
print(f"check-bootstrap-plan: {len(spoken)} roles filled by name are declared; {len(one_shot)} services are given something once, none of the {len(transparent)} that come back after a crash; {len(roots | resolved)} roots spoken of are served")
