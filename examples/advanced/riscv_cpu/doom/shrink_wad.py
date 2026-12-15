#!/usr/bin/env python3
"""
shrink_wad.py - Build a compact, valid BSD-licensed Freedoom Phase 1 IWAD
(`freedoom_demo.wad`) for bare-metal RV32IM Doom.

Strips:
  - Music (D_*) and sound effect (DS*, DP*, GENMIDI, DMXGUS) lumps
  - Episodes 2-4 maps (and unused E1 maps beyond the selected set)
  - Unreferenced wall textures, patches (P1_START..P1_END), and flats (F1_START..F1_END)
  - Unused intermission/ending screens (WIMAP1/2, PFUB1/2, VICTORY2, BOSSBACK)

Keeps:
  - E1M1 (New Game start) and E1M6 (DEMO1 attract mode map) by default
  - All Episode 1 shareware switches, animated textures/flats, SKY1, UI/HUD,
    PLAYPAL, COLORMAP, sprites (S_START..S_END), FREEDOOM marker, and DEMO1
  - Aliases DEMO2 and DEMO3 directory entries to DEMO1 so attract loop cycles cleanly
"""

import argparse
import gzip
import os
import struct
import sys

MAP_LUMPS = {
    "THINGS", "LINEDEFS", "SIDEDEFS", "VERTEXES", "SEGS",
    "SSECTORS", "NODES", "SECTORS", "REJECT", "BLOCKMAP",
}

# Episode 1 shareware switches (from p_switch.c, episode == 1)
E1_SWITCH_SUFFIXES = [
    "BRCOM", "BRN1", "BRN2", "BRNGN", "BROWN", "COMM", "COMP", "DIRT",
    "EXIT", "GRAY", "GRAY1", "METAL", "PIPE", "SLAD", "STARG", "STON1",
    "STON2", "STONE", "STRTN",
]

# Animated texture (start, end) pairs from p_spec.c
TEX_ANIM_RANGES = [
    ("BLODGR1", "BLODGR4"),
    ("SLADRIP1", "SLADRIP3"),
    ("BLODRIP1", "BLODRIP4"),
    ("FIREWALA", "FIREWALL"),
    ("GSTFONT1", "GSTFONT3"),
    ("FIRELAV3", "FIRELAVA"),
    ("FIREMAG1", "FIREMAG3"),
    ("FIREBLU1", "FIREBLU2"),
    ("ROCKRED1", "ROCKRED3"),
    ("BFALL1", "BFALL4"),
    ("SFALL1", "SFALL4"),
    ("WFALL1", "WFALL4"),
    ("DBRAIN1", "DBRAIN4"),
]

# Animated flat (start, end) pairs from p_spec.c
FLAT_ANIM_RANGES = [
    ("NUKAGE1", "NUKAGE3"),
    ("FWATER1", "FWATER4"),
    ("SWATER1", "SWATER4"),
    ("LAVA1", "LAVA4"),
    ("BLOOD1", "BLOOD3"),
    ("RROCK05", "RROCK08"),
    ("SLIME01", "SLIME04"),
    ("SLIME05", "SLIME08"),
    ("SLIME09", "SLIME12"),
]

DROP_GRAPHICS = {
    "WIMAP1", "WIMAP2", "PFUB1", "PFUB2", "VICTORY2", "BOSSBACK",
    "DEMO2", "DEMO3", "DEMO4",
}


def decode_name(raw8: bytes) -> str:
    return raw8.split(b"\x00", 1)[0].decode("ascii", "replace").upper()


def encode_name(name: str) -> bytes:
    b = name.upper().encode("ascii")[:8]
    return b.ljust(8, b"\x00")


def is_map_marker(name: str) -> bool:
    return (
        len(name) == 4
        and name[0] == "E"
        and name[2] == "M"
        and name[1].isdigit()
        and name[3].isdigit()
    )


def parse_textures(raw: bytes, pnames: list[str]):
    """Parse a TEXTURE1/TEXTURE2 lump into a list of texture dicts."""
    numtex = struct.unpack_from("<I", raw, 0)[0]
    offs = struct.unpack_from(f"<{numtex}I", raw, 4)
    textures = []
    for o in offs:
        name = decode_name(raw[o:o + 8])
        masked, width, height, coldir, patchcount = struct.unpack_from(
            "<IHHII", raw, o + 8
        )
        # Note: mtexture header is 22 bytes:
        #   char name[8], int masked (4), short width (2), short height (2),
        #   int columndirectory (4), short patchcount (2)
        masked, width, height, coldir, patchcount = struct.unpack_from(
            "<IHH4sH", raw, o + 8
        )
        patches = []
        for j in range(patchcount):
            poff = o + 22 + j * 10
            ox, oy, pidx, stepdir, colormap = struct.unpack_from("<hhHHH", raw, poff)
            patches.append((ox, oy, pnames[pidx], stepdir, colormap))
        textures.append({
            "name": name,
            "masked": masked,
            "width": width,
            "height": height,
            "coldir": coldir,
            "patches": patches,
        })
    return textures


def build_textures_lump(textures: list[dict], pname_to_idx: dict[str, int]) -> bytes:
    """Serialize a TEXTURE1/TEXTURE2 lump."""
    numtex = len(textures)
    header_size = 4 + 4 * numtex
    entries = []
    offsets = []
    cur = header_size
    for t in textures:
        offsets.append(cur)
        buf = bytearray()
        buf += encode_name(t["name"])
        buf += struct.pack(
            "<IHH4sH",
            t["masked"],
            t["width"],
            t["height"],
            t["coldir"],
            len(t["patches"]),
        )
        for ox, oy, pname, stepdir, colormap in t["patches"]:
            buf += struct.pack("<hhHHH", ox, oy, pname_to_idx[pname], stepdir, colormap)
        entries.append(bytes(buf))
        cur += len(buf)
    out = bytearray()
    out += struct.pack("<I", numtex)
    out += struct.pack(f"<{numtex}I", *offsets)
    for e in entries:
        out += e
    return bytes(out)


def shrink_wad(src_path: str, dst_path: str, keep_maps: set[str]):
    with open(src_path, "rb") as f:
        data = f.read()

    ident, numlumps, dirofs = struct.unpack_from("<4sII", data, 0)
    if ident != b"IWAD":
        raise ValueError(f"Expected IWAD, got {ident!r}")

    lumps = []
    lump_map = {}
    for i in range(numlumps):
        pos, size, raw_name = struct.unpack_from("<II8s", data, dirofs + i * 16)
        name = decode_name(raw_name)
        lumps.append((name, pos, size))
        lump_map[name] = (pos, size)

    # 1. Collect textures and flats referenced by kept maps
    used_tex = {"AASTINKY", "AASHITTY", "SKY1"}
    for suf in E1_SWITCH_SUFFIXES:
        used_tex.add("SW1" + suf)
        used_tex.add("SW2" + suf)

    used_flats = {"F_SKY1", "FLOOR7_2", "FLOOR4_8", "GRNROCK"}

    for idx, (nm, pos, size) in enumerate(lumps):
        if nm in keep_maps:
            for j in range(idx + 1, min(idx + 12, len(lumps))):
                lnm, lpos, lsize = lumps[j]
                if lnm not in MAP_LUMPS:
                    break
                if lnm == "SIDEDEFS":
                    for k in range(0, lsize, 30):
                        for off in (4, 12, 20):
                            tn = decode_name(data[lpos + k + off:lpos + k + off + 8])
                            if tn and tn != "-":
                                used_tex.add(tn)
                elif lnm == "SECTORS":
                    for k in range(0, lsize, 26):
                        for off in (4, 12):
                            fn = decode_name(data[lpos + k + off:lpos + k + off + 8])
                            if fn:
                                used_flats.add(fn)

    # 2. Parse PNAMES, TEXTURE1, TEXTURE2
    ppos, psize = lump_map["PNAMES"]
    num_pnames = struct.unpack_from("<I", data, ppos)[0]
    pnames = [
        decode_name(data[ppos + 4 + i * 8:ppos + 4 + (i + 1) * 8])
        for i in range(num_pnames)
    ]

    tex1_pos, tex1_size = lump_map["TEXTURE1"]
    tex1 = parse_textures(data[tex1_pos:tex1_pos + tex1_size], pnames)
    tex2 = []
    if "TEXTURE2" in lump_map:
        tex2_pos, tex2_size = lump_map["TEXTURE2"]
        tex2 = parse_textures(data[tex2_pos:tex2_pos + tex2_size], pnames)

    # Preserve texture 0 (dummy texture) and any texture animation ranges whose members are used
    all_tex_names = [t["name"] for t in tex1] + [t["name"] for t in tex2]
    if tex1:
        used_tex.add(tex1[0]["name"])
    for start_nm, end_nm in TEX_ANIM_RANGES:
        if start_nm in all_tex_names and end_nm in all_tex_names:
            i0 = all_tex_names.index(start_nm)
            i1 = all_tex_names.index(end_nm)
            if i0 <= i1:
                span = all_tex_names[i0:i1 + 1]
                if any(t in used_tex for t in span):
                    used_tex.update(span)

    kept_tex1 = [t for t in tex1 if t["name"] in used_tex]
    kept_tex2 = [t for t in tex2 if t["name"] in used_tex]

    # Collect required patches and rebuild PNAMES
    used_patches = set()
    for t in kept_tex1 + kept_tex2:
        for _, _, pname, _, _ in t["patches"]:
            used_patches.add(pname)

    new_pnames = [p for p in pnames if p in used_patches]
    pname_to_idx = {p: i for i, p in enumerate(new_pnames)}

    new_pnames_bytes = struct.pack("<I", len(new_pnames)) + b"".join(
        encode_name(p) for p in new_pnames
    )
    new_tex1_bytes = build_textures_lump(kept_tex1, pname_to_idx)
    new_tex2_bytes = build_textures_lump(kept_tex2, pname_to_idx) if kept_tex2 else None

    # 3. Expand flat animation ranges in original WAD order
    flat_names = []
    in_f = False
    for nm, pos, size in lumps:
        if nm in ("F_START", "F1_START", "F2_START", "F3_START"):
            in_f = True
        elif nm in ("F_END", "F1_END", "F2_END", "F3_END"):
            in_f = False
        elif in_f and size > 0:
            flat_names.append(nm)

    for start_nm, end_nm in FLAT_ANIM_RANGES:
        if start_nm in flat_names and end_nm in flat_names:
            i0 = flat_names.index(start_nm)
            i1 = flat_names.index(end_nm)
            if i0 <= i1:
                span = flat_names[i0:i1 + 1]
                if any(fl in used_flats for fl in span):
                    used_flats.update(span)

    # 4. Build output lump stream
    out_lumps = []  # list of (name, bytes_or_alias_str)
    in_sec = "TOP"
    cur_map = None

    for nm, pos, size in lumps:
        # Section markers
        if nm in ("S_START", "P_START", "P1_START", "P2_START", "P3_START",
                  "F_START", "F1_START", "F2_START", "F3_START"):
            in_sec = nm
            out_lumps.append((nm, b""))
            continue
        if nm in ("S_END", "P_END", "P1_END", "P2_END", "P3_END",
                  "F_END", "F1_END", "F2_END", "F3_END"):
            in_sec = "TOP"
            out_lumps.append((nm, b""))
            continue

        if in_sec in ("P_START", "P1_START", "P2_START", "P3_START"):
            if nm in used_patches:
                out_lumps.append((nm, data[pos:pos + size]))
            continue

        if in_sec in ("F_START", "F1_START", "F2_START", "F3_START"):
            if nm in used_flats:
                out_lumps.append((nm, data[pos:pos + size]))
            continue

        if in_sec == "S_START":
            out_lumps.append((nm, data[pos:pos + size]))
            continue

        # TOP section
        if is_map_marker(nm):
            cur_map = nm
            if nm in keep_maps:
                out_lumps.append((nm, data[pos:pos + size]))
            continue
        if cur_map is not None and nm in MAP_LUMPS:
            if cur_map in keep_maps:
                out_lumps.append((nm, data[pos:pos + size]))
            continue
        cur_map = None

        # Strip audio lumps
        if nm.startswith("D_") or nm.startswith("DS") or nm.startswith("DP"):
            continue
        if nm in ("GENMIDI", "DMXGUS"):
            continue
        if nm in DROP_GRAPHICS:
            continue

        # Replace rebuilt lumps
        if nm == "PNAMES":
            out_lumps.append((nm, new_pnames_bytes))
            continue
        if nm == "TEXTURE1":
            out_lumps.append((nm, new_tex1_bytes))
            continue
        if nm == "TEXTURE2":
            if new_tex2_bytes is not None:
                out_lumps.append((nm, new_tex2_bytes))
            continue

        out_lumps.append((nm, data[pos:pos + size]))

    # Alias DEMO2 and DEMO3 to DEMO1 so attract loop never loads stripped maps
    out_lumps.append(("DEMO2", "@DEMO1"))
    out_lumps.append(("DEMO3", "@DEMO1"))

    # 5. Serialize IWAD with 4-byte aligned lump offsets
    body = bytearray(12)  # placeholder for IWAD header
    directory = []
    recorded_locs = {}

    for nm, payload in out_lumps:
        if isinstance(payload, str) and payload.startswith("@"):
            target = payload[1:]
            loc_pos, loc_size = recorded_locs[target]
            directory.append((loc_pos, loc_size, nm))
            continue

        if len(payload) == 0:
            directory.append((0, 0, nm))
            recorded_locs[nm] = (0, 0)
            continue

        # 4-byte align lump data for fast aligned word access on RV32
        pad = (-len(body)) & 3
        if pad:
            body += b"\x00" * pad
        lpos = len(body)
        lsize = len(payload)
        body += payload
        directory.append((lpos, lsize, nm))
        recorded_locs[nm] = (lpos, lsize)

    pad = (-len(body)) & 3
    if pad:
        body += b"\x00" * pad
    out_dirofs = len(body)

    for lpos, lsize, nm in directory:
        body += struct.pack("<II8s", lpos, lsize, encode_name(nm))

    struct.pack_into("<4sII", body, 0, b"IWAD", len(directory), out_dirofs)

    with open(dst_path, "wb") as f:
        f.write(body)

    gz_size = len(gzip.compress(bytes(body), compresslevel=9))
    print(f"Wrote {dst_path}:")
    print(f"  Maps kept : {sorted(keep_maps)}")
    print(f"  Lumps     : {len(directory)} (down from {numlumps})")
    print(f"  Textures  : {len(kept_tex1)} + {len(kept_tex2)} (down from {len(tex1)} + {len(tex2)})")
    print(f"  Patches   : {len(new_pnames)} (down from {num_pnames})")
    print(f"  Raw size  : {len(body):,} bytes ({len(body)/1024/1024:.2f} MiB)")
    print(f"  Gzip size : {gz_size:,} bytes ({gz_size/1024/1024:.2f} MiB)")


def main():
    ap = argparse.ArgumentParser(description="Create compact Freedoom Phase 1 IWAD for RV32IM Doom")
    ap.add_argument(
        "--src",
        default="/home/dev/.cache/freedoom/freedoom-0.13.0/freedoom1.wad",
        help="Input Freedoom Phase 1 IWAD path",
    )
    ap.add_argument(
        "--dst",
        default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "freedoom_demo.wad"),
        help="Output compact IWAD path",
    )
    ap.add_argument(
        "--maps",
        default="E1M1,E1M6",
        help="Comma-separated list of maps to keep (default: E1M1,E1M6)",
    )
    args = ap.parse_args()
    keep_maps = {m.strip().upper() for m in args.maps.split(",") if m.strip()}
    shrink_wad(args.src, args.dst, keep_maps)


if __name__ == "__main__":
    main()
