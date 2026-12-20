#!/usr/bin/env python3
"""Wrap an x86-64 ET_DYN module ELF as an AstroOS .amod package."""
import argparse, pathlib, struct, subprocess, sys
p=argparse.ArgumentParser();p.add_argument('elf');p.add_argument('output');p.add_argument('name');a=p.parse_args()
name=a.name.encode('utf-8')
if not name or len(name)>60 or b'/' in name: sys.exit('module name must be 1..60 UTF-8 bytes and contain no slash')
elf=pathlib.Path(a.elf).read_bytes()
try: out=subprocess.check_output(['nm','-D','--defined-only',a.elf],text=True)
except (OSError,subprocess.CalledProcessError) as e: sys.exit(f'nm failed: {e}')
entry=None
for line in out.splitlines():
    fields=line.split()
    if len(fields)>=3 and fields[-1]=='astro_module_init': entry=int(fields[0],16); break
if entry is None: sys.exit('ELF must export astro_module_init')
header=bytearray(96);header[:8]=b'ASTMOD\0\0';struct.pack_into('<HHIQQHH',header,8,1,96,1,len(elf),entry,len(name),0);header[36:36+len(name)]=name
pathlib.Path(a.output).parent.mkdir(parents=True,exist_ok=True);pathlib.Path(a.output).write_bytes(header+elf)
print(f'packed {a.name}: {len(elf)} ELF bytes, entry 0x{entry:x}', file=sys.stderr)
