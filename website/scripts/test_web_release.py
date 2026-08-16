#!/usr/bin/env python3
"""Regression tests and synthetic fixture for the web release gate."""

import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

from web_release import IMAGE_NAME, MANIFEST_NAME, stage, validate_bundle

COMMIT = "0123456789abcdef0123456789abcdef01234567"
IMAGE_ID = bytes(range(1, 33))
SITE = Path(__file__).parent.parent / "public"
FONT_FILES = (
    "Inter-latin.woff2",
    "IBM-Plex-Mono-Regular.woff2",
    "IBM-Plex-Mono-Medium.woff2",
    "IBM-Plex-Mono-Bold.woff2",
)
PRELOADED_FONT_FILES = (
    "Inter-latin.woff2",
    "IBM-Plex-Mono-Regular.woff2",
    "IBM-Plex-Mono-Bold.woff2",
)


def fixture_image():
    header = bytearray(24)
    header[0] = 0xE9
    header[1] = 2
    header[4:8] = (0x40380000).to_bytes(4, "little")
    header[12:14] = (5).to_bytes(2, "little")
    header[15:17] = (0).to_bytes(2, "little")
    header[17:19] = (199).to_bytes(2, "little")
    header[23] = 1

    descriptor = bytearray(320)
    descriptor[:4] = (0xABCD5432).to_bytes(4, "little")
    descriptor[16:22] = b"1.2.3\0"
    descriptor[48:64] = b"ferris-firmware\0"
    descriptor[144:176] = IMAGE_ID
    descriptor[256:296] = COMMIT.encode()
    code = b"\x01\x02\x03\x04"

    image = header
    for load, payload in [(0x3C000020, descriptor), (0x40380000, code)]:
        image.extend(load.to_bytes(4, "little"))
        image.extend(len(payload).to_bytes(4, "little"))
        image.extend(payload)
    checksum = 0xEF
    for byte in descriptor + code:
        checksum ^= byte
    checksum_end = (len(image) + 16) & ~15
    image.extend(bytes(checksum_end - len(image) - 1))
    image.append(checksum)
    image.extend(hashlib.sha256(image).digest())
    return bytes(image)


def stage_fixture(directory):
    directory = Path(directory)
    source = directory.parent / "fixture.bin"
    source.write_bytes(fixture_image())
    try:
        stage(source, directory, "test-release", COMMIT)
    finally:
        source.unlink(missing_ok=True)


class WebReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.directory = Path(self.temporary.name) / "firmware"
        stage_fixture(self.directory)

    def tearDown(self):
        self.temporary.cleanup()

    def test_staged_bundle_is_coherent(self):
        manifest = validate_bundle(self.directory)
        self.assertEqual(manifest["firmware_version"], "1.2.3")
        self.assertEqual(manifest["image_id"], IMAGE_ID.hex())

    def test_old_schema_is_rejected(self):
        manifest = json.loads((self.directory / MANIFEST_NAME).read_text("utf-8"))
        old = {key: manifest[key] for key in ("version", "file", "size", "sha256")}
        (self.directory / MANIFEST_NAME).write_text(json.dumps(old), "utf-8")

        with self.assertRaisesRegex(ValueError, "schema is stale"):
            validate_bundle(self.directory)

    def test_mismatched_image_is_rejected(self):
        image = self.directory / IMAGE_NAME
        data = bytearray(image.read_bytes())
        data[-1] ^= 1
        image.write_bytes(data)

        with self.assertRaisesRegex(ValueError, "SHA-256 does not match"):
            validate_bundle(self.directory)

    def test_image_requires_appended_sha256(self):
        for flag in (0, 2):
            data = bytearray(fixture_image())
            data[23] = flag
            with self.subTest(flag=flag), self.assertRaisesRegex(
                ValueError, "appended SHA-256"
            ):
                stage_bytes(data)

        data = bytearray(fixture_image())
        del data[-32:]
        with self.assertRaisesRegex(ValueError, "truncated or trailing"):
            stage_bytes(data)

    def test_image_requires_valid_appended_sha256(self):
        data = bytearray(fixture_image())
        data[-1] ^= 1
        with self.assertRaisesRegex(ValueError, "appended SHA-256 is invalid"):
            stage_bytes(data)

    def test_image_revision_range_must_include_supported_reader(self):
        for offset, revision in ((15, 4), (17, 2)):
            data = bytearray(fixture_image())
            data[offset : offset + 2] = revision.to_bytes(2, "little")
            reseal(data)
            with self.subTest(offset=offset), self.assertRaisesRegex(
                ValueError, "chip revision"
            ):
                stage_bytes(data)

    def test_image_accepts_current_and_unbounded_revision_ranges(self):
        for maximum in (0, 3, 199, 0xFFFF):
            data = bytearray(fixture_image())
            data[17:19] = maximum.to_bytes(2, "little")
            reseal(data)
            with self.subTest(maximum=maximum):
                stage_bytes(data)

    def test_legacy_revision_byte_is_ignored(self):
        data = bytearray(fixture_image())
        data[14] = 0xFF
        reseal(data)
        stage_bytes(data)

    def test_descriptor_text_requires_a_zero_filled_tail(self):
        for offset, message in ((54, "firmware version"), (96, "project name")):
            data = bytearray(fixture_image())
            data[offset] = ord("x")
            reseal(data)
            with self.subTest(offset=offset), self.assertRaisesRegex(ValueError, message):
                stage_bytes(data)


class WebsiteFontTests(unittest.TestCase):
    def test_declared_fonts_are_self_hosted_and_preloaded(self):
        html = (SITE / "index.html").read_text("utf-8")
        css = (SITE / "styles.css").read_text("utf-8")

        self.assertNotIn("fonts.googleapis.com", html + css)
        self.assertEqual(css.count("font-display: swap"), len(FONT_FILES))
        for name in FONT_FILES:
            self.assertIn(f'"/assets/fonts/{name}"', css)
            self.assertEqual((SITE / "assets" / "fonts" / name).read_bytes()[:4], b"wOF2")
        for name in PRELOADED_FONT_FILES:
            self.assertIn(f'<link rel="preload" href="/assets/fonts/{name}"', html)
        self.assertNotIn(
            '<link rel="preload" href="/assets/fonts/IBM-Plex-Mono-Medium.woff2"',
            html,
        )

        self.assertIn("font-weight: 100 900", css)
        self.assertIn("font-family: var(--sans)", css)
        self.assertIn("font: 11px var(--mono)", css)


def reseal(data):
    cursor = 24
    checksum = 0xEF
    for _ in range(data[1]):
        length = int.from_bytes(data[cursor + 4 : cursor + 8], "little")
        start = cursor + 8
        cursor = start + length
        for byte in data[start:cursor]:
            checksum ^= byte
    checksum_end = (cursor + 16) & ~15
    data[checksum_end - 1] = checksum
    data[checksum_end:] = hashlib.sha256(data[:checksum_end]).digest()


def stage_bytes(data):
    with tempfile.TemporaryDirectory() as temporary:
        temporary = Path(temporary)
        image = temporary / "input.bin"
        image.write_bytes(data)
        destination = temporary / "firmware"
        try:
            stage(image, destination, "test-release", COMMIT)
        except ValueError:
            assert not destination.exists()
            raise


def mutate(command, directory):
    directory = Path(directory)
    if command == "old-schema":
        manifest = json.loads((directory / MANIFEST_NAME).read_text("utf-8"))
        old = {key: manifest[key] for key in ("version", "file", "size", "sha256")}
        (directory / MANIFEST_NAME).write_text(json.dumps(old), "utf-8")
    elif command == "mismatch":
        image = directory / IMAGE_NAME
        data = bytearray(image.read_bytes())
        data[-1] ^= 1
        image.write_bytes(data)
    else:
        stage_fixture(directory)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] in {"fixture", "old-schema", "mismatch"}:
        mutate(sys.argv[1], sys.argv[2])
    else:
        unittest.main()
