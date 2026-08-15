#!/bin/sh
set -eu

is_character_device() { test -c "$1"; }
bootloader_hash() { sha256sum "$1" | cut -d ' ' -f 1; }
set_paths() {
  firmware="$root/firmware/target/riscv32imc-unknown-none-elf/release/ferris-firmware"
  bootloader="$root/firmware/bootloader/ferris-bootloader.bin"
}

require_port() {
  case "$1" in
    /dev/ttyACM*) suffix=${1#/dev/ttyACM} ;;
    *) suffix= ;;
  esac
  case "$suffix" in
    ''|*[!0-9]*) echo "refusing non-ACM serial port: $1" >&2; return 1 ;;
  esac
  is_character_device "$1" || {
    echo "not an existing character device: $1" >&2
    return 1
  }
}

require_line() {
  test "$(printf '%s\n' "$board_info" | grep -c "^$1\$")" -eq 1 || {
    echo "unsafe or ambiguous board-info: expected $1" >&2
    return 1
  }
}

main() {
  if [ "$#" -ne 1 ]; then
    echo "usage: $0 /dev/ttyACM<n>" >&2
    return 2
  fi

  espflash_version=$(espflash --version 2>&1) || {
    echo "espflash 4.5.0 is required" >&2
    return 1
  }
  test "$espflash_version" = 'espflash 4.5.0' || {
    echo "espflash 4.5.0 is required; got: $espflash_version" >&2
    return 1
  }

  root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
  set_paths
  port=$1
  require_port "$port"
  test -f "$firmware" || {
    echo "build firmware first: cd firmware && cargo build --release" >&2
    return 1
  }
  test -f "$bootloader" &&
    test "$(bootloader_hash "$bootloader")" = \
      7aa50cc097763a47d00a7700df5b172c9b3df4c940fbf4984ab7496560c9c55e || {
        echo "rollback bootloader is missing or does not match the reviewed artifact" >&2
        return 1
      }

  properties=$(udevadm info --query=property --name="$port") || {
    echo "could not identify USB device for $port" >&2
    return 1
  }
  test "$(printf '%s\n' "$properties" | grep -c '^ID_VENDOR_ID=303a$')" -eq 1 &&
    test "$(printf '%s\n' "$properties" | grep -c '^ID_MODEL_ID=1001$')" -eq 1 || {
      echo "refusing USB device other than 303a:1001" >&2
      return 1
    }

  board_info=$(espflash board-info --chip esp32c3 --port "$port" --before usb-reset \
    --after no-reset --non-interactive --skip-update-check 2>&1) || {
      echo "$board_info" >&2
      return 1
    }
  require_line 'Chip type:         esp32c3\( (revision v[0-9][0-9]*\.[0-9][0-9]*)\)\{0,1\}' || return 1
  require_line 'Flash size:        16MB' || return 1
  require_line 'Flags: 0x00000000 (0)' || return 1
  require_line 'Secure Boot: Disabled' || return 1
  require_line 'Flash Encryption: Disabled' || return 1
  if printf '%s\n' "$board_info" | grep -q '^USB Access: Disabled$'; then
    echo "unsafe board-info: USB access is disabled" >&2
    return 1
  fi

  tmp=$(mktemp -d) || return 1
  trap 'rm -r -- "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM
  canonical="$tmp/partitions.bin"
  installed="$tmp/installed.bin"
  espflash partition-table --to-binary --skip-update-check \
    --output "$canonical" "$root/firmware/partitions.csv" || return 1
  test "$(wc -c < "$canonical")" -eq 3072 || {
    echo "generated partition table is not exactly 0xc00 bytes" >&2
    return 1
  }
  espflash read-flash --chip esp32c3 --port "$port" --before no-reset \
    --after no-reset --non-interactive --skip-update-check 0x8000 0xc00 "$installed" || return 1
  test "$(wc -c < "$installed")" -eq 3072 && cmp -s "$canonical" "$installed" || {
    echo "reader partition table does not exactly match firmware/partitions.csv" >&2
    return 1
  }

  espflash flash --chip esp32c3 --port "$port" --before no-reset \
    --after hard-reset --non-interactive --skip-update-check \
    --flash-size 16mb --flash-mode dio --flash-freq 80mhz \
    --bootloader "$bootloader" \
    --partition-table "$root/firmware/partitions.csv" \
    --target-app-partition app0 --erase-parts otadata "$firmware"
}

if [ "${FERRIS_PROVISION_TEST_SOURCE_ONLY:-0}" != 1 ]; then
  main "$@"
fi
