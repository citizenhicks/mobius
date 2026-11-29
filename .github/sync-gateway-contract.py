#!/usr/bin/env python3
"""Synchronize native protocol constants and package version requirements.

The framework contract and package manifest are authoritative. Build scripts
use --check; maintainers run without it when updating the gateway contract.
"""
import argparse
from pathlib import Path
import re


def replace(path, pattern, value, check):
    original = path.read_text()
    updated, count = re.subn(pattern, lambda match: match[1] + value + match[2], original)
    if count != 1:
        raise SystemExit(f"Expected one contract declaration in {path}")
    if original != updated:
        if check:
            raise SystemExit(f"Gateway contract mismatch in {path}; run sync-gateway-contract.py")
        path.write_text(updated)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--swift", type=Path, action="append", default=[])
    parser.add_argument("--python-fixture", type=Path, action="append", default=[])
    parser.add_argument("--cloud", type=Path, help="Cloud ingress contract declaration")
    args = parser.parse_args()
    core = Path(__file__).resolve().parents[1]
    wire_source = (core / "crates/mobius-gateway/src/wire.rs").read_text()
    contract = (core / "crates/mobius/src/contract.rs").read_text()
    wire = re.search(r"pub const WIRE: u16 = (\d+);", contract)[1]
    storage = re.search(r"pub const STORAGE: u32 = (\d+);", contract)[1]
    gateway = (core / "crates/mobius-gateway/Cargo.toml").read_text()
    gateway_version = re.search(r'^version = "([^"]+)"', gateway, re.M)[1]
    core_manifest = (core / "crates/mobius/Cargo.toml").read_text()
    core_version = re.search(r'^version = "([^"]+)"', core_manifest, re.M)[1]
    frame_bytes = re.search(r"pub const MAX_FRAME_BYTES: usize = ([^;]+);", wire_source)[1]
    session_files = (core / "crates/mobius/src/backend/session_files.rs").read_text()
    read_chunk = re.search(r"pub const MAX_READ_CHUNK_BYTES: usize = ([^;]+);", session_files)[1]
    dictation_input = (core / "crates/mobius/src/backend/model/dictation/input.rs").read_text()
    dictation_chunk = re.search(r"pub const MAX_CHUNK_BYTES: usize = ([^;]+);", dictation_input)[1]
    channel = core / "crates/mobius-gateway/src/channel.rs"
    replace(channel, r'(const SUBPROTOCOL: &str = "mobius-wire-)\d+(")', wire, args.check)
    replace(channel, r'(const PROLOGUE: &\[u8\] = b"mobius-gateway-wire-)\d+(")', wire, args.check)
    pairing = core / "crates/mobius-gateway/src/command/connection.rs"
    replace(pairing, r'(mobius-pair:wire-)\d+(\|)', wire, args.check)
    if args.cloud:
        replace(args.cloud, r'(export const WIRE = )\d+(;)', wire, args.check)
    for swift in args.swift:
        replace(swift, r"(let gatewayWireVersion = )\d+()", wire, args.check)
        if "gatewayDictationChunkBytes" in swift.read_text():
            replace(swift, r"(let gatewayDictationChunkBytes = )[^\n]+()", dictation_chunk, args.check)
        if "maximumGatewayFrameBytes" in swift.read_text():
            replace(swift, r"(let maximumGatewayFrameBytes = )[^\n]+()", frame_bytes, args.check)
        if "gatewayReadChunkBytes" in swift.read_text():
            replace(swift, r"(let gatewayReadChunkBytes = )[^\n]+()", read_chunk, args.check)
    for fixture in args.python_fixture:
        replace(fixture, r"(?m)^(WIRE = )\d+()$", wire, args.check)
    cli = core / "crates/mobius-cli/Cargo.toml"
    replace(cli, r'(?m)^(mobius-gateway = \{ version = ")[^"]+(".*)$', "=" + gateway_version, args.check)
    print(f"Gateway contracts: wire-{wire}, storage-{storage}, core {core_version}, gateway {gateway_version}")


if __name__ == "__main__":
    main()
