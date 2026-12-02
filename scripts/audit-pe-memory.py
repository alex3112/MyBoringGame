"""Read-only PE memory-import audit. Keep generated reports outside the repository.

Requires pefile and capstone. Never loads or executes the supplied image.
Byte-scan call candidates are not a control-flow or reachability proof.
"""
import argparse
import hashlib
import json
from pathlib import Path
import struct

import capstone
import pefile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--rva", action="append", default=[], type=lambda x: int(x, 0))
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    output = args.output.resolve()
    if output == root or root in output.parents:
        parser.error("Reports derived from a game must be outside the repository")
    data = args.image.read_bytes()
    pe = pefile.PE(data=data)
    if pe.FILE_HEADER.Machine != 0x8664:
        parser.error("Only x86-64 PE images are supported")
    base = pe.OPTIONAL_HEADER.ImageBase
    sections = []
    executable = []
    for section in pe.sections:
        sections.append(dict(name=section.Name.rstrip(b"\0").decode(errors="replace"),
                             rva=section.VirtualAddress, virtual_size=section.Misc_VirtualSize,
                             raw_size=section.SizeOfRawData))
        if section.Characteristics & 0x20000000:
            executable.append((section.VirtualAddress, section.get_data()))
    imports = {}
    for dll in getattr(pe, "DIRECTORY_ENTRY_IMPORT", []):
        for item in dll.imports:
            name = item.name.decode(errors="replace") if item.name else f"ordinal_{item.ordinal}"
            if name.startswith("XMem") or name == "D3D12ConfigureVirtualMemoryX":
                imports[item.address - base] = dict(name=name, dll=dll.dll.decode(), iat_rva=item.address-base)
    functions = [(entry.struct.BeginAddress, entry.struct.EndAddress)
                 for entry in getattr(pe, "DIRECTORY_ENTRY_EXCEPTION", [])]
    def owner(rva):
        return [dict(begin=start, end=end) for start, end in functions if start <= rva < end]
    # RIP-relative FF /2 calls and FF /4 jump thunks, scanned at every byte.
    calls = {key: [] for key in imports}
    thunks = {}
    for start, code in executable:
        for opcode in (b"\xff\x15", b"\xff\x25"):
            pos = code.find(opcode)
            while pos >= 0:
                if pos + 6 <= len(code):
                    site = start + pos
                    target = site + 6 + struct.unpack_from("<i", code, pos + 2)[0]
                    if target in imports:
                        if opcode == b"\xff\x25":
                            thunks[site] = target
                        else:
                            calls[target].append(dict(rva=site, kind="indirect_iat_candidate"))
                pos = code.find(opcode, pos + 1)
    for start, code in executable:
        pos = code.find(b"\xe8")
        while pos >= 0:
            if pos + 5 <= len(code):
                site = start + pos
                target = site + 5 + struct.unpack_from("<i", code, pos + 1)[0]
                if target in thunks:
                    calls[thunks[target]].append(dict(rva=site, kind="direct_thunk_candidate", thunk=target))
            pos = code.find(b"\xe8", pos + 1)
    decoder = capstone.Cs(capstone.CS_ARCH_X86, capstone.CS_MODE_64)
    decoded_functions = {}
    for entries in calls.values():
        for candidate in entries:
            owners = owner(candidate["rva"])
            candidate["owners"] = owners
            candidate["instruction_boundary_from_owner"] = False
            if len(owners) == 1:
                begin, end = owners[0]["begin"], owners[0]["end"]
                if begin not in decoded_functions:
                    decoded_functions[begin] = {
                        i.address: (i.mnemonic, i.op_str) for i in
                        decoder.disasm(pe.get_data(begin, end-begin), begin)}
                instruction = decoded_functions[begin].get(candidate["rva"])
                candidate["instruction_boundary_from_owner"] = bool(instruction and instruction[0] == "call")
    targets = []
    for rva in args.rva:
        owners = owner(rva)
        begin = owners[0]["begin"] if len(owners) == 1 else rva
        end = owners[0]["end"] if len(owners) == 1 else rva + 64
        decoded = list(decoder.disasm(pe.get_data(begin, end-begin), begin))
        lines = [dict(rva=i.address, size=i.size, mnemonic=i.mnemonic, operands=i.op_str)
                 for i in decoded]
        boundary = any(i.address == rva for i in decoded)
        targets.append(dict(rva=rva, owners=owners, instruction_boundary_from_owner=boundary,
                            decoded_to_end=bool(decoded) and decoded[-1].address+decoded[-1].size == end,
                            instructions=lines))
    for key, entry in imports.items():
        entry["call_candidates"] = sorted(calls[key], key=lambda x: x["rva"])
        entry["candidate_count"] = len(calls[key])
    report = dict(image=str(args.image.resolve()), size=len(data), sha256=hashlib.sha256(data).hexdigest(),
                  image_base=hex(base), machine=hex(pe.FILE_HEADER.Machine),
                  optional_header_magic=hex(pe.OPTIONAL_HEADER.Magic), sections=sections,
                  runtime_function_entries=len(functions), imports=list(imports.values()), targets=targets,
                  caveats=["Import references originate in byte scans; per-site boundary validation is recorded separately and does not prove reachability.",
                           "Runtime function entries may describe fragments, not unique C++ functions.",
                           "Static analysis does not prove runtime ordering or resource semantics."])
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(report, indent=2), encoding="utf-8")
    print(json.dumps(dict(output=str(output), size=len(data), sha256=report["sha256"],
                         runtime_function_entries=len(functions),
                         imports={v["name"]: v["candidate_count"] for v in imports.values()},
                         targets=[{k:v for k,v in t.items() if k != "instructions"} for t in targets]), indent=2))


if __name__ == "__main__":
    main()
