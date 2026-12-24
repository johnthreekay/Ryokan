#!/usr/bin/env python3
"""Write src/services/download_client/sabnzbd/messages.rs.

SABnzbd puts a failed job's reason in its own interface language. This reads
the translations out of the catalogs SABnzbd ships (`po/main` in its source,
the same texts as the `locale` folder of its Docker image) at the release tags
given. Keep the older tags when adding a new one: people run old versions, and
a finished job keeps the words it was filed with.

Usage, from the repository root:
    python3 -I scripts/sabnzbd-messages.py 3.7.2 4.5.5 5.0.4 5.2.0
    cargo fmt

It stops when none of the tags knows a message, which means SABnzbd reworded
it: look in `sabnzbd/*.py` for what is assigned to `fail_msg` now.
"""

import ast
import io
import pathlib
import sys
import tarfile
import urllib.request

OUT = "src/services/download_client/sabnzbd/messages.rs"
SOURCE = "https://codeload.github.com/sabnzbd/sabnzbd/tar.gz/refs/tags/"

RELEASE_AT_FAULT = [
    "Repair failed, not enough repair blocks (%s short)",
    'Some files failed to verify against "%s"',
    "RAR files failed to verify",
    "Unpacking failed, unable to find %s",
    "Unpacking failed, CRC error",
    "Unpacking failed, archive requires a password",
    "Unusable RAR file",
    "Corrupt RAR file",
    "Aborted, encryption detected",
    "Aborted, unwanted extension detected",
    "Duplicate NZB",
    "Pre-queue script marked job as failed",
]

# A pair is a message and what SABnzbd fills in, itself translated.
LOCAL_FAILURES = [
    "Unpacking failed, write error or disk is full?",
    "Unpacking failed, disk full",
    ("Repairing failed, %s", "Disk full"),
    "Post-processing was aborted",
    "Failed to move files",
]

HEADER = """\
//! What SABnzbd says when it blames the release, in every language it ships.
//!
//! Only these texts end a grab as a failed download, which blocklists the
//! release and deletes its data. Everything else leaves the job waiting,
//! wordings this list doesn't know included, so a list that has gone out of
//! date never deletes anything.
//!
//! Left out because they can also mean trouble on SABnzbd's machine:
//! `Unpacking failed, %s` and `Repairing failed, %s` (any error, a full disk
//! with an older 7-Zip or par2 too), `File join of %s failed`, and `Invalid
//! par2 files or invalid PAR2 parameters` (mostly the user's own parameters,
//! says SABnzbd's source).
//!
//! Generated from SABnzbd's own catalogs, not edited by hand. To refresh, add
//! its newest release tag to the end of:
//! `python3 -I scripts/sabnzbd-messages.py {tags}`

/// A message in English, which a language without a translation shows, and
/// its translations. `%s` is where SABnzbd fills something in.
pub(super) type Message = (&'static str, &'static [&'static str]);
"""


def catalog(text):
    """The translations a .po file has. Fuzzy ones are not compiled in."""
    found, msgid, msgstr, into, fuzzy = {}, None, "", None, False
    for line in [*text.splitlines(), 'msgid ""']:
        if line.startswith("#,"):
            fuzzy = "fuzzy" in line
        elif line.startswith("msgid "):
            if msgid and msgstr:
                found[msgid] = msgstr
            msgid, msgstr, into = ast.literal_eval(line[6:]), "", "msgid"
        elif line.startswith("msgstr "):
            msgstr, into = ast.literal_eval(line[7:]), "msgstr"
            if fuzzy:
                msgid, fuzzy = None, False
        elif line.startswith('"') and into == "msgid":
            msgid += ast.literal_eval(line)
        elif line.startswith('"') and msgid is not None:
            msgstr += ast.literal_eval(line)
    return found


def catalogs(tag):
    """The messages SABnzbd has at `tag`, and each language's catalog."""
    with urllib.request.urlopen(SOURCE + tag) as response:
        source = tarfile.open(fileobj=io.BytesIO(response.read()))
    known, languages = "", {}
    for member in source.getmembers():
        path = pathlib.PurePosixPath(member.name)
        if path.parts[1:3] == ("po", "main") and member.isfile():
            text = source.extractfile(member).read().decode("utf-8")
            if path.suffix == ".pot":
                known = text
            else:
                languages[path.stem] = catalog(text)
    return known, languages


def table(name, messages, tags, doc, attribute=""):
    out = [f"\n{doc}\n{attribute}pub(super) const {name}: &[Message] = &["]
    for message in messages:
        text, filled_in = message if isinstance(message, tuple) else (message, None)
        for part in filter(None, (text, filled_in)):
            if not any(repr_po(part) in known for known, _ in tags):
                sys.exit(f"no tag has {part!r}")

        def full(translate):
            whole = translate(text)
            return whole.replace("%s", translate(filled_in)) if filled_in else whole

        english = full(lambda part: part)
        out.append(f"({rust(english)}, &[")
        for language in sorted({lang for _, langs in tags for lang in langs}):
            seen = []
            for _, languages in tags:
                words = languages.get(language, {})
                said = full(lambda part: words.get(part, part)).strip()
                if said != english and said not in seen:
                    seen.append(said)
                    assert said.count("%s") == english.count("%s"), said
            out += [f"{rust(said)}, // {language}" for said in seen]
        out.append("]),")
    return "\n".join([*out, "];\n"])


def repr_po(text):
    return 'msgid "' + text.replace('"', '\\"') + '"'


def rust(text):
    return '"' + text.replace("\\", "\\\\").replace('"', '\\"') + '"'


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    tags = [catalogs(tag) for tag in sys.argv[1:]]
    pathlib.Path(OUT).write_text(
        HEADER.format(tags=" ".join(sys.argv[1:]))
        + table("RELEASE_AT_FAULT", RELEASE_AT_FAULT, tags, "/// The release is at fault.")
        + table(
            "LOCAL_FAILURES",
            LOCAL_FAILURES,
            tags,
            "/// SABnzbd's own machine is at fault: these must never match the list above.",
            "#[cfg(test)]\n",
        ),
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()
