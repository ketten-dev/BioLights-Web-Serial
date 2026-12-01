#!/usr/bin/env python3
"""Zet een RP2040-firmware (.elf) om naar .uf2 voor de RPI-RP2-schijf.

Gebruik:  python tools/elf2uf2.py <firmware.elf> <firmware.uf2>

Geen externe afhankelijkheden. Neemt alle PT_LOAD-segmenten met inhoud die in
flash (0x10000000..0x11000000) geladen worden, op hun laadadres (LMA), en
schrijft die als 256-byte UF2-blokken met de RP2040-family-ID.
"""
import struct
import sys

UF2_MAGIC_START0 = 0x0A324655
UF2_MAGIC_START1 = 0x9E5D5157
UF2_MAGIC_END = 0x0AB16F30
UF2_FLAG_FAMILY_ID_PRESENT = 0x00002000
RP2040_FAMILY_ID = 0xE48BFF56
FLASH_START, FLASH_END = 0x10000000, 0x11000000
PAGE = 256


def load_segments(elf: bytes):
    if elf[:4] != b"\x7fELF" or elf[4] != 1 or elf[5] != 1:
        sys.exit("geen 32-bit little-endian ELF-bestand")
    e_phoff, = struct.unpack_from("<I", elf, 0x1C)
    e_phentsize, e_phnum = struct.unpack_from("<HH", elf, 0x2A)
    segments = []
    for i in range(e_phnum):
        p_type, p_offset, _vaddr, p_paddr, p_filesz, _memsz, _flags, _align = struct.unpack_from(
            "<8I", elf, e_phoff + i * e_phentsize
        )
        if p_type != 1 or p_filesz == 0:  # alleen PT_LOAD met inhoud
            continue
        if not (FLASH_START <= p_paddr and p_paddr + p_filesz <= FLASH_END):
            sys.exit(f"segment op 0x{p_paddr:08x} ligt niet in flash; verkeerde memory.x?")
        segments.append((p_paddr, elf[p_offset : p_offset + p_filesz]))
    if not segments:
        sys.exit("geen laadbare segmenten gevonden")
    return segments


def to_pages(segments):
    pages = {}
    for addr, data in segments:
        for i, byte in enumerate(data):
            a = addr + i
            page = pages.setdefault(a & ~(PAGE - 1), bytearray(PAGE))
            page[a % PAGE] = byte
    return dict(sorted(pages.items()))


def build_uf2(pages) -> bytes:
    total = len(pages)
    out = bytearray()
    for n, (addr, data) in enumerate(pages.items()):
        header = struct.pack(
            "<8I",
            UF2_MAGIC_START0,
            UF2_MAGIC_START1,
            UF2_FLAG_FAMILY_ID_PRESENT,
            addr,
            PAGE,
            n,
            total,
            RP2040_FAMILY_ID,
        )
        block = header + bytes(data) + bytes(476 - PAGE) + struct.pack("<I", UF2_MAGIC_END)
        assert len(block) == 512
        out += block
    return bytes(out)


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    elf = open(sys.argv[1], "rb").read()
    pages = to_pages(load_segments(elf))
    if FLASH_START not in pages:
        sys.exit("geen boot2 op 0x10000000: de chip zou niet starten")
    uf2 = build_uf2(pages)
    open(sys.argv[2], "wb").write(uf2)
    first, last = min(pages), max(pages) + PAGE
    print(f"{sys.argv[2]}: {len(pages)} blokken, flash 0x{first:08x}-0x{last:08x} ({(last - first) // 1024} KB)")


if __name__ == "__main__":
    main()
