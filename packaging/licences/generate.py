#!/usr/bin/env python3
"""Writes THIRD-PARTY-LICENCES.txt, with the licences of everything that is built into the programs.

Run it after a change to Cargo.lock. With --check, it only says whether the file still fits. Needs the version of
`cargo about` below: cargo install --locked --features cli cargo-about@VERSION

What `cargo about` cannot see is in notices.toml. Whenever something is not clear, this fails instead of leaving it out.
"""

import json
import re
import subprocess
import sys
import textwrap
import tomllib
from fnmatch import fnmatchcase
from pathlib import Path

CARGO_ABOUT = "0.9.3"
PROGRAMS = ["cleandesk-agent", "cleandesk-server", "cleandesk-viewer"]
WIDTH = 80
# The same text for everyone, without a copyright line to fill in.
SAME_FOR_ALL = {"Apache-2.0", "BSL-1.0", "MPL-2.0", "Unlicense"}
LICENCE_FILE = re.compile(r"(.*[-_.])?(licen[cs]es?|copying|copyright|notices?|patents|ofl|ufl)([-_.].*)?", re.I)
# What can have code in C, C++ or assembly.
SOURCE = {".asm", ".c", ".cc", ".cpp", ".h", ".hpp", ".inc", ".s"}
# What can be between a copyright line and the conditions there, without being about the owners.
AUTHOR = r"All rights reserved\.$|(Written|Modified|Lots of modifications) by |(brief|file|File:) "
NATIVE = {".a", ".asm", ".c", ".cc", ".cpp", ".lib", ".m", ".otf", ".s", ".ttf", ".woff", ".woff2"}

here = Path(__file__).resolve().parent
root = here.parent.parent
output = root / "THIRD-PARTY-LICENCES.txt"


def fail(*problems):
    sys.exit("\n".join(f"error: {problem}" for problem in problems))


def run(*command):
    done = subprocess.run(command, cwd=root, stdout=subprocess.PIPE, encoding="utf-8")
    if done.returncode != 0:
        fail(f"this did not work: {' '.join(command)}")
    return done.stdout


def shipped(targets):
    """The libraries in the programs, without those that only run while building."""
    packages = [word for program in PROGRAMS for word in ("-p", program)]
    workspace = json.loads(run("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"))["packages"]
    ours = {(package["name"], package["version"]) for package in workspace}
    found = set()
    for target in targets:
        tree = run("cargo", "tree", "--locked", "--target", target, "--edges", "normal,no-proc-macro",
                   "--prefix", "none", "--format", "{p}", *packages)
        for line in filter(None, tree.splitlines()):
            name, version = line.split(" ")[:2]
            found.add((name, version.removeprefix("v")))
    return found - ours


def squeeze(text):
    return " ".join(text.split())


def apache_terms(text):
    """What is the same in every copy, however it is laid out."""
    text = squeeze(re.sub(r"\([a-z]\)", "", text.replace("https:", "http:")))
    start, end = text.find("TERMS AND CONDITIONS FOR USE"), text.find("END OF TERMS AND CONDITIONS")
    return text[start:end if end > 0 else None].strip()


def names(libraries):
    text = ", ".join(f"{name} {version}" for name, version in sorted(libraries))
    return "\n".join(textwrap.wrap(text, WIDTH, break_on_hyphens=False))


def tidy(text):
    """Short lines, because the viewer shows them without wrapping."""
    lines = []
    for line in text.removeprefix("\ufeff").replace("\f", "").expandtabs().splitlines():
        line = line.rstrip()
        indent = line[:len(line) - len(line.lstrip())]
        lines += textwrap.wrap(line, WIDTH, subsequent_indent=indent, break_on_hyphens=False) or [""]
    return "\n".join(lines).strip("\n")


def section(title, about, text):
    head = [title, *textwrap.wrap(squeeze(about), WIDTH, break_on_hyphens=False)]
    return "\n".join(["=" * WIDTH, *head, "-" * WIDTH, "", tidy(text), "", ""])


def in_order(folder, pattern="*"):
    """The same order on every system."""
    return sorted((path for path in folder.rglob(pattern) if path.is_file()), key=Path.as_posix)


def read_notice(text, ignored):
    """The owners and the conditions at the top of a file in C, `None` if there are none, or `False` if that is not in the
    usual form: copyright lines, perhaps who wrote it, and then the conditions of a BSD licence."""
    # Without the marks of comments.
    text = "\n".join(squeeze(line.lstrip("/*;@! \t").rstrip("*/ \t")) for line in text.splitlines())
    conditions = re.findall(r"(?s)Redistribution and use.*?SUCH\s+DAMAGE\.", text)
    names, above = [], False
    for line in re.sub(r"(?s)Redistribution and use.*?SUCH\s+DAMAGE\.", "CONDITIONS", text).splitlines():
        if line == "CONDITIONS":
            above = False
        elif re.match(r"(\(c\) )?copyright\b.*\d{4}", line, re.I):
            names.append(line)
            above = True
        elif above and re.match(r"\d{4}(-\d{4})?,? [A-Z]", line):
            # One more, who shares the word with the line before.
            names.append(f"Copyright (c) {line}")
        elif above and line and not re.match(AUTHOR, line) and line not in ignored:
            return False
        elif re.search(r"copyright|©|^\(c\) ?\d{4}|licen[cs]e|permission is|public domain", line, re.I) and line not in ignored:
            return False
    if above or "\ufffd" in "".join(names) or bool(names) != (len(set(map(squeeze, conditions))) == 1):
        return False
    return (names, conditions[0]) if names else None


def owners(notice, folders, problems):
    """The owners that the sources of a library name, each with the conditions in the same files. Its own licence file
    does not always have everyone."""
    texts = {}
    for version, folder in folders(notice["crate"]):
        unused = {pattern: False for pattern in notice["unused"]}
        for path in in_order(folder / notice["sources"]):
            if path.suffix.lower() not in SOURCE:
                continue
            inside = path.relative_to(folder / notice["sources"]).as_posix()
            skipped = [pattern for pattern in unused if fnmatchcase(inside, pattern)]
            unused.update(dict.fromkeys(skipped, True))
            if skipped:
                continue
            found = read_notice(path.read_text("utf-8", errors="replace"), notice["ignored"])
            if found is False:
                problems.append(f"{notice['crate']} {version}: the notice in {inside} is not in the usual form. Read it, "
                                "and add it to notices.toml")
            elif found:
                names, conditions = found
                words = " ".join(re.findall(r"\w+", conditions.lower()))
                texts.setdefault(words, (conditions, set()))[1].update(names)
        problems += [f"{notice['crate']} {version}: nothing is called {pattern} any more. Look at what is new, and change "
                     "notices.toml" for pattern, found in unused.items() if not found]
    return ["\n".join(sorted(names)) + "\n\n" + text for _, (text, names) in sorted(texts.items())]


def protocols(entries, folders, problems):
    """The Wayland protocols, whose descriptions have their copyright lines inside. Most have the same text after that."""
    texts = {}
    for entry in entries:
        for version, folder in folders(entry["crate"]):
            for path in in_order(folder, "*.xml"):
                if path.name in entry.get("unused", []) or "tests" in path.relative_to(folder).parts:
                    continue
                found = re.search(r"<copyright>(.*?)</copyright>", path.read_text("utf-8"), re.S)
                if not found:
                    problems.append(f"{entry['crate']} {version}: {path.name} has no copyright lines")
                    continue
                lines = [line.strip() for line in re.sub(r"<!\[CDATA\[|\]\]>", "", found[1]).strip().splitlines()]
                owners = [line for line in lines if re.match(r"copyright|©", line, re.I)]
                permission = "\n".join(line for line in lines if line not in owners).strip("\n")
                if "WARRANT" not in permission:
                    problems.append(f"{entry['crate']} {version}: {path.name} only names its licence")
                texts.setdefault(squeeze(permission), (permission, set()))[1].update(owners)
    return "\n\n\n".join("\n".join(sorted(owners)) + "\n\n" + text for _, (text, owners) in sorted(texts.items()))


def generate():
    version = run("cargo", "about", "--version").split()[-1]
    if version != CARGO_ABOUT:
        fail(f"this needs cargo-about {CARGO_ABOUT}, and not {version}")
    about = tomllib.loads((here / "about.toml").read_text("utf-8"))
    notices = tomllib.loads((here / "notices.toml").read_text("utf-8"))
    libraries = shipped(about["targets"])
    # It needs all of them on the disk, also those for other systems. Offline, so that the result is always the same.
    run("cargo", "fetch", "--locked")
    result = json.loads(run("cargo", "about", "generate", "--workspace", "--frozen", "--format", "json",
                            "--config", str(here / "about.toml"), "--manifest-path", "Cargo.toml"))

    problems = []
    where, licences = {}, []
    for licence in result["licenses"]:
        users = set()
        for user in licence["used_by"]:
            crate = user["crate"]
            library = crate["name"], crate["version"]
            if library in libraries:
                users.add(library)
                where[library] = Path(crate["manifest_path"]).parent
        if users:
            licences.append((licence, users))
    problems += [f"{name} {version} has no known licence" for name, version in sorted(libraries - where.keys())]

    def folders(name):
        found = sorted((version, folder) for (other, version), folder in where.items() if other == name)
        if not found:
            problems.append(f"{name} is in notices.toml, but not in the programs any more")
        return found

    sections = [section("CleanDesk", "", (root / "LICENSE").read_text("utf-8"))]
    noticed, seen = set(), set()
    for notice in notices["notice"]:
        text = [(here / "texts" / name).read_text("utf-8") for name in notice.get("texts", [])]
        # Texts from elsewhere were only checked for these versions.
        for crate in notice.get("checked", []):
            name, _, version = crate.partition(" ")
            if "instead" in notice:
                noticed.add((name, version))
            if (name, version) not in libraries:
                problems.append(f"{crate} is in notices.toml, but not in the programs. If there is another version now, "
                                "check its licence and change it there")
        if "crate" in notice:
            for version, folder in folders(notice["crate"]):
                if "instead" in notice:
                    noticed.add((notice["crate"], version))
                for name in notice["files"]:
                    seen.add(folder / name)
                    if (folder / name).is_file():
                        text.append((folder / name).read_text("utf-8"))
                    else:
                        problems.append(f"{notice['crate']} {version} has no {name} any more")
            if "sources" in notice:
                text += owners(notice, folders, problems)
        sections.append(section(notice["title"], notice.get("about", ""), "\n\n\n".join(text)))
    sections.append(section("Wayland protocols", "Linux only.", protocols(notices["protocols"], folders, problems)))

    apache = next(l["text"] for l, _ in licences if l["id"] == "Apache-2.0" and not l["source_path"])
    texts = {}
    for licence, users in licences:
        kind, text = licence["id"], licence["text"]
        if kind == "Apache-2.0" and apache_terms(text) == apache_terms(apache):
            text = apache
        elif not licence["source_path"] and kind not in SAME_FOR_ALL:
            problems += [f"{name} {version} comes without the text of its licence, {kind}. Look for it, and add it to "
                         "notices.toml" for name, version in sorted(users - noticed)]
            continue
        texts.setdefault((kind, squeeze(text)), (licence["name"], text, set()))[2].update(users)
    for (kind, _), (name, text, users) in sorted(texts.items(), key=lambda item: (item[0][0], sorted(item[1][2]))):
        sections.append(section(f"{name} ({kind})\n\n{names(users)}", "", text))

    # What `cargo about` does not look at.
    known = notices["known"]
    for (name, version), folder in sorted(where.items()):
        native = False
        for path in in_order(folder):
            inside = path.relative_to(folder)
            if inside.parts[0] in ("benches", "examples", "tests"):
                continue
            native |= path.suffix.lower() in NATIVE
            # Next to Cargo.toml, `cargo about` only takes the licences that count.
            other = len(inside.parts) > 1 or re.search("notice|patents|third.?party", path.name, re.I)
            if other and path.suffix != ".rs" and any(map(LICENCE_FILE.fullmatch, inside.parts)) and path not in seen \
                    and f"{name}/{inside.as_posix()}" not in known["files"]:
                problems.append(f"{name} {version} has another licence in {inside}. Add it to notices.toml")
        if native and name not in known["native"]:
            problems.append(f"{name} {version} has C code, fonts or the like. Look at their licences, and add it to "
                            "notices.toml")
    if problems:
        fail(*problems)

    start = tidy((here / "start.txt").read_text("utf-8"))
    return start + "\n\n\n" + "\n".join(sections).rstrip("\n") + "\n"


if __name__ == "__main__":
    text = generate()
    if "--check" not in sys.argv[1:]:
        output.write_text(text, "utf-8", newline="\n")
    elif not output.exists() or output.read_bytes() != text.encode():
        fail(f"{output.name} does not fit any more. Run packaging/licences/generate.py")
