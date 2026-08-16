#!/bin/sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
script="$root/scripts/provision-reader.sh"
tmp=$(mktemp -d)
trap 'rm -r -- "$tmp"' EXIT HUP INT TERM
bin="$tmp/bin"
mkdir "$bin"

cat > "$bin/udevadm" <<'EOF'
#!/bin/sh
printf 'udevadm %s\n' "$*" >> "$MOCK_LOG"
printf '%s\n' "${MOCK_UDEV:-ID_VENDOR_ID=303a
ID_MODEL_ID=1001}"
EOF
cat > "$bin/espflash" <<'EOF'
#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$MOCK_LOG"
case "$1" in
  --version)
    test "${MOCK_VERSION_FAIL:-0}" = 0 || exit 1
    printf '%s\n' "${MOCK_VERSION_OUTPUT-espflash 4.5.0}"
    test -z "${MOCK_VERSION_STDERR:-}" || printf '%s\n' "$MOCK_VERSION_STDERR" >&2
    ;;
  board-info)
    test "${MOCK_BOARD_FAIL:-0}" = 0 || exit 1
    printf '%s\n' "${MOCK_BOARD_INFO:-Chip type:         esp32c3 (revision v0.3)
Flash size:        16MB
Security Information:
=====================
Flags: 0x00000000 (0)
Secure Boot: Disabled
Flash Encryption: Disabled}"
    ;;
  partition-table)
    while [ "$1" != --output ]; do shift; done
    test "${MOCK_GENERATE_FAIL:-0}" = 0 || exit 1
    dd if=/dev/zero of="$2" bs=3072 count=1 status=none
    ;;
  read-flash)
    test "${MOCK_READ_FAIL:-0}" = 0 || exit 1
    for output do :; done
    dd if=/dev/zero of="$output" bs="${MOCK_READ_SIZE:-3072}" count=1 status=none
    test "${MOCK_PARTITION_MISMATCH:-0}" = 0 || printf x | dd of="$output" conv=notrunc status=none
    ;;
  flash) ;;
  *) exit 2 ;;
esac
EOF
chmod +x "$bin/udevadm" "$bin/espflash"

export PATH="$bin:$PATH"
export MOCK_LOG="$tmp/espflash.log"
export FERRIS_PROVISION_TEST_SOURCE_ONLY=1
. "$script"
is_character_device() { return 0; }
firmware_fixture="$tmp/ferris-firmware"
bootloader_fixture="$tmp/ferris-bootloader.bin"
: > "$firmware_fixture"
: > "$bootloader_fixture"
set_paths() {
  firmware=$firmware_fixture
  bootloader=$bootloader_fixture
}
bootloader_hash() {
  if [ "${MOCK_BOOTLOADER_HASH:-valid}" = valid ]; then
    printf '%s\n' 7aa50cc097763a47d00a7700df5b172c9b3df4c940fbf4984ab7496560c9c55e
  else
    printf '0\n'
  fi
}

reset_mocks() {
  : > "$MOCK_LOG"
  unset MOCK_UDEV MOCK_BOARD_INFO MOCK_BOARD_FAIL MOCK_GENERATE_FAIL \
    MOCK_READ_FAIL MOCK_READ_SIZE MOCK_PARTITION_MISMATCH MOCK_BOOTLOADER_HASH \
    MOCK_VERSION_OUTPUT MOCK_VERSION_STDERR MOCK_VERSION_FAIL
}

assert_no_flash() {
  if grep -q '^flash ' "$MOCK_LOG"; then
    echo "unexpected flash command" >&2
    exit 1
  fi
}

reject() {
  reset_mocks
  eval "$1"
  if (main /dev/ttyACM7) >/dev/null 2>&1; then
    echo "unexpected success: $1" >&2
    exit 1
  fi
  assert_no_flash
}

reject_version() {
  reset_mocks
  eval "$1"
  if (main /dev/ttyACM7) >/dev/null 2>&1; then
    echo "unexpected version success: $1" >&2
    exit 1
  fi
  test "$(cat "$MOCK_LOG")" = --version || {
    echo "version rejection accessed provisioning inputs" >&2
    exit 1
  }
}

for invalid in /dev/ttyUSB0 /dev/ttyACM /dev/ttyACM7x /dev/ttyACM7/8 relative; do
  if require_port "$invalid" >/dev/null 2>&1; then
    echo "accepted invalid port: $invalid" >&2
    exit 1
  fi
done
is_character_device() { return 1; }
if require_port /dev/ttyACM7 >/dev/null 2>&1; then
  echo "accepted missing character device" >&2
  exit 1
fi
is_character_device() { return 0; }

reject_version "MOCK_VERSION_OUTPUT='espflash 4.4.0'; export MOCK_VERSION_OUTPUT"
reject_version 'MOCK_VERSION_OUTPUT=; export MOCK_VERSION_OUTPUT'
reject_version "MOCK_VERSION_OUTPUT='espflash 4.5.0
espflash 4.5.0'; export MOCK_VERSION_OUTPUT"
reject_version "MOCK_VERSION_OUTPUT='espflash v4.5.0'; export MOCK_VERSION_OUTPUT"
reject_version 'MOCK_VERSION_FAIL=1; export MOCK_VERSION_FAIL'
reject_version "MOCK_VERSION_STDERR='unexpected warning'; export MOCK_VERSION_STDERR"

reject 'MOCK_BOOTLOADER_HASH=corrupt; export MOCK_BOOTLOADER_HASH'
mv "$bootloader_fixture" "$bootloader_fixture.missing"
reject ':'
mv "$bootloader_fixture.missing" "$bootloader_fixture"

reject "MOCK_UDEV='ID_VENDOR_ID=dead
ID_MODEL_ID=1001'; export MOCK_UDEV"
reject "MOCK_UDEV='ID_VENDOR_ID=303a
ID_MODEL_ID=beef'; export MOCK_UDEV"
reject "MOCK_UDEV='ID_VENDOR_ID=303a
ID_VENDOR_ID=303a
ID_MODEL_ID=1001'; export MOCK_UDEV"
reject "MOCK_BOARD_INFO='Chip type:         esp32c6
Flash size:        16MB
Flags: 0x00000000 (0)
Secure Boot: Disabled
Flash Encryption: Disabled'; export MOCK_BOARD_INFO"
reject "MOCK_BOARD_INFO='Chip type:         esp32c3
Flash size:        8MB
Flags: 0x00000000 (0)
Secure Boot: Disabled
Flash Encryption: Disabled'; export MOCK_BOARD_INFO"
reject "MOCK_BOARD_INFO='Chip type:         esp32c3
Flash size:        16MB
Flags: 0x00000001 (1)
Secure Boot: Enabled
Flash Encryption: Disabled'; export MOCK_BOARD_INFO"
reject "MOCK_BOARD_INFO='Chip type:         esp32c3
Flash size:        16MB
Flags: 0x00000000 (0)
Secure Boot: Disabled
Flash Encryption: Enabled'; export MOCK_BOARD_INFO"
reject "MOCK_BOARD_INFO='Chip type:         esp32c3
Flash size:        16MB
Flags: 0x00000000 (0)
Secure Boot: Disabled
Flash Encryption: Disabled
USB Access: Disabled'; export MOCK_BOARD_INFO"
reject "MOCK_BOARD_INFO='Chip type:         esp32c3
Flash size:        16MB
Flags: 0x00000000 (0)
Secure Boot: Disabled'; export MOCK_BOARD_INFO"
reject "MOCK_BOARD_INFO='Chip type:         esp32c3
Flash size:        16MB
Flash size:        16MB
Flags: 0x00000000 (0)
Secure Boot: Disabled
Flash Encryption: Disabled'; export MOCK_BOARD_INFO"
reject 'MOCK_BOARD_FAIL=1; export MOCK_BOARD_FAIL'
reject 'MOCK_GENERATE_FAIL=1; export MOCK_GENERATE_FAIL'
reject 'MOCK_READ_FAIL=1; export MOCK_READ_FAIL'
reject 'MOCK_READ_SIZE=3071; export MOCK_READ_SIZE'
reject 'MOCK_PARTITION_MISMATCH=1; export MOCK_PARTITION_MISMATCH'

reset_mocks
(main /dev/ttyACM7) >/dev/null
test "$(sed -n '1p' "$MOCK_LOG")" = --version
test "$(grep -c '^--version$' "$MOCK_LOG")" -eq 1
test "$(grep -c '^flash ' "$MOCK_LOG")" -eq 1
test "$(grep -c '^board-info ' "$MOCK_LOG")" -eq 1
test "$(grep -c '^partition-table ' "$MOCK_LOG")" -eq 1
test "$(grep -c '^read-flash ' "$MOCK_LOG")" -eq 1
grep -q '^udevadm info --query=property --name=/dev/ttyACM7$' "$MOCK_LOG"
grep -q '^board-info .*--before usb-reset --after no-reset .*--non-interactive' "$MOCK_LOG"
grep -q '^read-flash .*--before no-reset --after no-reset .* 0x8000 0xc00 ' "$MOCK_LOG"
grep -q '^flash .*--before no-reset --after hard-reset .*--non-interactive' "$MOCK_LOG"
if grep -q -- '--no-skip' "$script" "$MOCK_LOG"; then
  echo "provisioning must allow checksum-based write skipping" >&2
  exit 1
fi
if grep -ERn '(espflash flash|espflash erase|cargo espflash flash|runner *=.*espflash)' \
  "$root/CLAUDE.md" "$root/firmware/README.md" "$root/docs" \
  "$root/benchmarks/ttfr/README.md" "$root/website/README.md" \
  "$root/scripts/profile-ttfr.sh" "$root/firmware/.cargo/config.toml"; then
  echo "unsafe direct flashing instruction remains" >&2
  exit 1
fi
printf 'provision-reader tests passed\n'
