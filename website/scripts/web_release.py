#!/usr/bin/env python3
"""Stage and validate the firmware bundle served by the web flasher."""

import argparse
import hashlib
import json
import os
import re
import sys
from pathlib import Path

IMAGE_NAME = "ferris-reader-x3.bin"
MANIFEST_NAME = "release.json"
SCHEMA = {
    "version",
    "firmware_version",
    "commit",
    "image_id",
    "file",
    "size",
    "sha256",
}
HEX_40 = re.compile(r"[0-9a-f]{40}\Z")
HEX_64 = re.compile(r"[0-9a-f]{64}\Z")
SLOT_OFFSET = 0x10000
SLOT_SIZE = 0x640000
SUPPORTED_CHIP_REVISION = 3
RANGES = (
    (0x3C000000, 0x3C800000),
    (0x3FC80000, 0x3FCE0000),
    (0x4037C000, 0x403E0000),
    (0x42000000, 0x42800000),
    (0x50000000, 0x50002000),
)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def word(data, offset):
    require(offset + 4 <= len(data), "firmware image is truncated")
    return int.from_bytes(data[offset : offset + 4], "little")


def text_field(data, offset, size, name):
    field = data[offset : offset + size]
    require(len(field) == size, f"firmware has no complete {name}")
    end = field.find(b"\0")
    require(end > 0 and not any(field[end:]), f"firmware has an invalid {name}")
    try:
        return field[:end].decode("utf-8")
    except UnicodeDecodeError as error:
        raise ValueError(f"firmware has an invalid {name}") from error


def in_range(address, length, ranges=RANGES):
    end = address + length
    return end <= 0xFFFFFFFF and any(
        address >= low and address < high and end <= high for low, high in ranges
    )


def validate_image(data):
    require(24 <= len(data) <= SLOT_SIZE, "firmware image has an invalid size")
    require(data[0] == 0xE9 and 1 <= data[1] <= 16, "invalid ESP image header")
    require(data[23] == 1, "firmware has no appended SHA-256")
    require(int.from_bytes(data[12:14], "little") == 5, "firmware is not ESP32-C3")
    minimum = int.from_bytes(data[15:17], "little")
    maximum = int.from_bytes(data[17:19], "little")
    require(
        minimum <= SUPPORTED_CHIP_REVISION
        and (maximum in (0, 0xFFFF) or SUPPORTED_CHIP_REVISION <= maximum),
        "firmware does not support the reader chip revision",
    )
    entry = word(data, 4)
    require(entry & 1 == 0 and in_range(entry, 0, RANGES[2:]), "invalid entry point")

    cursor = 24
    checksum = 0xEF
    contains_entry = False
    identity = None
    for segment in range(data[1]):
        load = word(data, cursor)
        length = word(data, cursor + 4)
        require(length % 4 == 0 and length < 0x1000000, "invalid segment size")
        start = cursor + 8
        end = start + length
        require(end <= len(data), "firmware segment is truncated")
        payload = data[start:end]
        if segment == 0:
            require(length >= 256, "firmware has no complete app descriptor")
            require(word(payload, 0) == 0xABCD5432, "invalid app descriptor magic")
            version = text_field(payload, 16, 32, "firmware version")
            project = text_field(payload, 48, 32, "project name")
            require(project == "ferris-firmware", "firmware belongs to another project")
            image_id = payload[144:176]
            require(any(image_id), "firmware has no ELF image ID")
            identity = (version, image_id.hex())
        require(load in (0, 4) or in_range(load, length), "invalid segment address")
        if in_range(load, 0, (RANGES[0], RANGES[3])):
            require(
                load % 0x10000 == (SLOT_OFFSET + start) % 0x10000,
                "misaligned mapped segment",
            )
        contains_entry |= length > 0 and load <= entry < load + length
        for byte in payload:
            checksum ^= byte
        cursor = end

    require(contains_entry, "entry point is outside the firmware segments")
    checksum_end = (cursor + 16) & ~15
    checksum_at = checksum_end - 1
    require(checksum_at < len(data), "firmware checksum is missing")
    require(not any(data[cursor:checksum_at]), "firmware checksum padding is invalid")
    require(data[checksum_at] == checksum, "firmware checksum is invalid")
    expected_end = checksum_end + 32
    require(len(data) == expected_end, "firmware has truncated or trailing data")
    require(
        hashlib.sha256(data[:checksum_end]).digest() == data[checksum_end:],
        "firmware appended SHA-256 is invalid",
    )
    require(identity is not None, "firmware identity is missing")
    return identity


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f"manifest repeats {key}")
        result[key] = value
    return result


def load_manifest(path):
    try:
        manifest = json.loads(path.read_text("utf-8"), object_pairs_hook=unique_object)
    except (OSError, UnicodeError, json.JSONDecodeError) as error:
        raise ValueError("release manifest is missing or invalid") from error
    require(type(manifest) is dict and set(manifest) == SCHEMA, "release manifest schema is stale")
    for field in SCHEMA - {"size"}:
        require(type(manifest[field]) is str and manifest[field].strip(), f"invalid {field}")
    require(type(manifest["size"]) is int, "invalid firmware size")
    require(manifest["file"] == IMAGE_NAME, "unexpected firmware filename")
    require(HEX_40.fullmatch(manifest["commit"]), "invalid commit")
    require(HEX_64.fullmatch(manifest["image_id"]), "invalid image ID")
    require(HEX_64.fullmatch(manifest["sha256"]), "invalid SHA-256")
    require(
        24 <= manifest["size"] <= SLOT_SIZE,
        "invalid firmware size",
    )
    return manifest


def validate_bundle(directory):
    directory = Path(directory)
    manifest = load_manifest(directory / MANIFEST_NAME)
    try:
        data = (directory / IMAGE_NAME).read_bytes()
    except OSError as error:
        raise ValueError("firmware image is missing") from error
    require(len(data) == manifest["size"], "firmware size does not match manifest")
    digest = hashlib.sha256(data).hexdigest()
    require(digest == manifest["sha256"], "firmware SHA-256 does not match manifest")
    firmware_version, image_id = validate_image(data)
    require(firmware_version == manifest["firmware_version"], "firmware version does not match")
    require(image_id == manifest["image_id"], "firmware image ID does not match")
    require(manifest["commit"].encode() in data, "firmware does not embed release commit")
    return manifest


def stage(image, directory, version, commit, expected_sha256=None):
    image = Path(image)
    try:
        data = image.read_bytes()
    except OSError as error:
        raise ValueError("firmware image is missing") from error
    firmware_version, image_id = validate_image(data)
    require(type(version) is str and version.strip(), "invalid release version")
    require(HEX_40.fullmatch(commit), "invalid commit")
    require(commit.encode() in data, "firmware does not embed release commit")
    digest = hashlib.sha256(data).hexdigest()
    if expected_sha256 is not None:
        require(HEX_64.fullmatch(expected_sha256), "invalid approved SHA-256")
        require(digest == expected_sha256, "firmware does not match approved SHA-256")
    manifest = {
        "version": version,
        "firmware_version": firmware_version,
        "commit": commit,
        "image_id": image_id,
        "file": IMAGE_NAME,
        "size": len(data),
        "sha256": digest,
    }
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    image_tmp = directory / f".{IMAGE_NAME}.tmp"
    manifest_tmp = directory / f".{MANIFEST_NAME}.tmp"
    try:
        image_tmp.write_bytes(data)
        manifest_tmp.write_text(json.dumps(manifest, indent=2) + "\n", "utf-8")
        os.replace(image_tmp, directory / IMAGE_NAME)
        os.replace(manifest_tmp, directory / MANIFEST_NAME)
    finally:
        image_tmp.unlink(missing_ok=True)
        manifest_tmp.unlink(missing_ok=True)
    validate_bundle(directory)


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    check = commands.add_parser("check")
    check.add_argument("directory", type=Path)
    create = commands.add_parser("stage")
    create.add_argument("image", type=Path)
    create.add_argument("directory", type=Path)
    create.add_argument("--version", required=True)
    create.add_argument("--commit", required=True)
    create.add_argument("--expected-sha256")
    args = parser.parse_args()
    try:
        if args.command == "check":
            validate_bundle(args.directory)
        else:
            stage(args.image, args.directory, args.version, args.commit, args.expected_sha256)
    except ValueError as error:
        print(f"web firmware bundle rejected: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
