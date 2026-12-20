#!/usr/bin/env python3
"""Generates src/deid_table.rs from the DocBook XML of DICOM PS3.15.

Usage (offline, from a downloaded copy of
https://dicom.nema.org/medical/dicom/current/source/docbook/part15/part15.xml):

    python3 -I tools/gen_deid_table.py part15.xml > src/deid_table.rs

Reads Table E.1-1 (Application Level Confidentiality Profile Attributes) and Table E.3.10-1 (Safe Private
Attributes). Python 3 standard library only.
"""

import re
import sys
import xml.etree.ElementTree as ET

NS = "{http://docbook.org/ns/docbook}"
XML_ID = "{http://www.w3.org/XML/1998/namespace}id"

PROFILE_TABLE = "table_E.1-1"
SAFE_PRIVATE_TABLE = "table_E.3.10-1"

# Attribute name, tag, retired, in standard composite IOD, basic profile, 10 option columns.
PROFILE_COLUMNS = 15
ACTION_COLUMNS_START = 4
EXPECTED_ACTION_HEADERS = [
    "Basic Prof.",
    "Rtn. Safe Priv. Opt.",
    "Rtn. UIDs Opt.",
    "Rtn. Dev. Id. Opt.",
    "Rtn. Inst. Id. Opt.",
    "Rtn. Pat. Chars. Opt.",
    "Rtn. Long. Full Dates Opt.",
    "Rtn. Long. Modif. Dates Opt.",
    "Clean Desc. Opt.",
    "Clean Struct. Cont. Opt.",
    "Clean Graph. Opt.",
]

ACTION_CONSTS = {
    "": "__",
    "D": "D_",
    "Z": "Z_",
    "X": "X_",
    "K": "K_",
    "C": "C_",
    "U": "U_",
    "Z/D": "ZD",
    "X/Z": "XZ",
    "X/D": "XD",
    "X/Z/D": "XZD",
    "X/Z/U*": "XZU",
}
ACTION_VARIANTS = {
    "D_": "D",
    "Z_": "Z",
    "X_": "X",
    "K_": "K",
    "C_": "C",
    "U_": "U",
    "ZD": "ZOrD",
    "XZ": "XOrZ",
    "XD": "XOrD",
    "XZD": "XOrZOrD",
    "XZU": "XOrZOrUStar",
}

PRIVATE_ATTRIBUTES = "(gggg,eeee) where gggg is odd"


def fail(message):
    sys.exit(f"gen_deid_table: {message}")


def text(element):
    return " ".join("".join(element.itertext()).split())


def find_table(root, xml_id):
    for table in root.iter(NS + "table"):
        if table.get(XML_ID) == xml_id:
            return table
    fail(f"table {xml_id} not found")


def rows(table, part):
    section = table.find(NS + part)
    if section is None:
        fail(f"{table.get(XML_ID)} has no {part}")
    return [[text(cell) for cell in row] for row in section.findall(NS + "tr")]


def edition(root):
    subtitle = root.find(NS + "subtitle")
    match = re.search(r"\b(\d{4}[a-z])\b", text(subtitle) if subtitle is not None else "")
    if not match:
        fail("edition not found in the subtitle")
    return match.group(1)


def hex_mask(digits):
    """Value and mask of 4 hex digits where `x` matches any digit."""
    value = mask = 0
    for digit in digits:
        value <<= 4
        mask <<= 4
        if digit in "xX":
            continue
        value |= int(digit, 16)
        mask |= 0xF
    return value, mask


def tag_pattern(tag):
    """(value, mask) of a 32-bit tag; repeating groups like 50xx and 60xx only match even groups (PS3.5 7.6)."""
    if tag == PRIVATE_ATTRIBUTES:
        return 0x0001_0000, 0x0001_0000
    match = re.fullmatch(r"\(([0-9A-Fx]{4}),([0-9A-Fx]{4})\)", tag)
    if not match:
        fail(f"unexpected tag {tag!r}")
    group, group_mask = hex_mask(match.group(1))
    element, element_mask = hex_mask(match.group(2))
    if group_mask != 0xFFFF:
        group_mask |= 0x0001
    return (group << 16) | element, (group_mask << 16) | element_mask


def profile_rules(root):
    table = find_table(root, PROFILE_TABLE)
    header = rows(table, "thead")
    if len(header) != 1 or len(header[0]) != PROFILE_COLUMNS:
        fail(f"{PROFILE_TABLE}: expected one header row with {PROFILE_COLUMNS} columns")
    if header[0][ACTION_COLUMNS_START:] != EXPECTED_ACTION_HEADERS:
        fail(f"{PROFILE_TABLE}: unexpected action columns {header[0][ACTION_COLUMNS_START:]}")
    exact, masked = {}, []
    for row in rows(table, "tbody"):
        if len(row) != PROFILE_COLUMNS:
            fail(f"{PROFILE_TABLE}: row with {len(row)} columns: {row}")
        name, tag = row[0], row[1]
        actions = row[ACTION_COLUMNS_START:]
        for action in actions:
            if action not in ACTION_CONSTS:
                fail(f"{PROFILE_TABLE}: unknown action {action!r} for {tag}")
        if not actions[0]:
            fail(f"{PROFILE_TABLE}: no basic profile action for {tag}")
        value, mask = tag_pattern(tag)
        rule = (value, mask, [ACTION_CONSTS[action] for action in actions], f"{tag} {name}")
        if mask == 0xFFFF_FFFF:
            if value in exact:
                fail(f"{PROFILE_TABLE}: duplicate tag {tag}")
            exact[value] = rule
        else:
            masked.append(rule)
    # Specific patterns first: repeating groups before the generic private attributes rule.
    masked.sort(key=lambda rule: (-bin(rule[1]).count("1"), rule[0]))
    return [exact[value] for value in sorted(exact)], masked


def safe_private(root):
    table = find_table(root, SAFE_PRIVATE_TABLE)
    header = rows(table, "thead")
    if len(header) != 1 or header[0][:3] != ["Data Element", "Private Creator", "VR"]:
        fail(f"{SAFE_PRIVATE_TABLE}: unexpected header {header}")
    entries = set()
    for row in rows(table, "tbody"):
        match = re.fullmatch(r"\(([0-9A-Fa-f]{4}),xx([0-9A-Fa-f]{2})\)", row[0])
        if not match or not row[1]:
            fail(f"{SAFE_PRIVATE_TABLE}: unexpected row {row}")
        group = int(match.group(1), 16)
        if group % 2 == 0:
            fail(f"{SAFE_PRIVATE_TABLE}: even group in {row}")
        entries.add((group, int(match.group(2), 16), row[1]))
    return sorted(entries)


def rust_str(value):
    if not value.isascii() or any(ch in value for ch in '"\\') or not value.isprintable():
        fail(f"unexpected characters in {value!r}")
    return f'"{value}"'


def action_list(actions):
    return " ".join(f"{action},".ljust(4) for action in actions).rstrip().rstrip(",")


def emit(out, edition_name, exact, masked, safe):
    w = out.write
    w(f"// @generated by tools/gen_deid_table.py from DICOM PS3.15 {edition_name}; do not edit.\n")
    w("// Regenerate: python3 -I tools/gen_deid_table.py part15.xml > src/deid_table.rs\n\n")
    w("use crate::deid::{RawAction, Rule, SafePrivate};\n\n")
    w(f'pub const EDITION: &str = "{edition_name}";\n\n')
    w("const __: Option<RawAction> = None;\n")
    for const, variant in ACTION_VARIANTS.items():
        w(f"const {const}: Option<RawAction> = Some(RawAction::{variant});\n")
    w("\n/// Table E.1-1 with exact tags, sorted by tag. Actions: Basic Profile, then the option columns in `Column` order.\n")
    w(f"pub static RULES: [Rule; {len(exact)}] = [\n")
    for value, _, actions, comment in exact:
        w(f"    Rule::exact(0x{value >> 16:04X}_{value & 0xFFFF:04X}, [{action_list(actions)}]), // {comment}\n")
    w("];\n\n")
    w("/// Table E.1-1 rows with masked tags, most specific first.\n")
    w(f"pub static MASKED_RULES: [Rule; {len(masked)}] = [\n")
    for value, mask, actions, comment in masked:
        w(
            f"    Rule::masked(0x{value >> 16:04X}_{value & 0xFFFF:04X}, 0x{mask >> 16:04X}_{mask & 0xFFFF:04X}, "
            f"[{action_list(actions)}]), // {comment}\n"
        )
    w("];\n\n")
    w("/// Table E.3.10-1, sorted by group, element and creator.\n")
    w(f"pub static SAFE_PRIVATE: [SafePrivate; {len(safe)}] = [\n")
    for group, element, creator in safe:
        w(f"    SafePrivate::new(0x{group:04X}, 0x{element:02X}, {rust_str(creator)}),\n")
    w("];\n")


def main():
    if len(sys.argv) != 2:
        fail("usage: gen_deid_table.py part15.xml")
    root = ET.parse(sys.argv[1]).getroot()
    exact, masked = profile_rules(root)
    emit(sys.stdout, edition(root), exact, masked, safe_private(root))


if __name__ == "__main__":
    main()
