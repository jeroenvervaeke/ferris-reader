# Rollback bootloader

`ferris-bootloader.bin` is the ESP32-C3 second-stage bootloader used by cable
provisioning. It is reproducibly built with ESP-IDF v5.5.1 from the official
image pinned by digest:

```text
espressif/idf@sha256:dfa2d076c796769c07c155eba6c672b9f395aec943b2ba3701b73379b5f9e884
```

Run `./firmware/bootloader/build.sh`. The generated `sdkconfig` is checked for
rollback, a four-byte custom RTC reservation, and disabled skip-validation
options. [`record-loaded-partition.patch`](record-loaded-partition.patch)
changes one upstream branch so every successfully loaded app partition is
recorded in retained RTC memory and its custom health word is cleared before
launch, without enabling unsafe deep-sleep validation skips. It also hardens
all OTA-state rewrites: sequence/state complements are stored in the otherwise
unused label, the invalid record body is read back before its CRC is programmed
without another erase, and the committed record is read back again. This makes
power loss during erase or either program phase fail closed. A narrow bridge
accepts the standard updater's proven PENDING-to-VALID transition in place, so
the active rollback record is never erased, and normalizes only its exact
next-sequence NEW peer before selection. A non-hardened NEW peer must retain at
least one bit set in both its sequence and preserved inverse-sequence label.
That permanent contradiction survives every partial erase and prevents the
record from becoming a strict or PENDING-to-VALID record before normalization.
Compatible firmware can therefore still switch safely. Flash encryption is
deliberately unsupported by this four-byte commit and is already rejected
during provisioning and browser inspection.
The build fails
if the reviewed patch no longer applies exactly; its
SHA-256 is
`29ed19181687e75b56f5e676c556071e3eb38fafeae91e95d007e85873d18790`.
The raw IDF build artifact has SHA-256
`974ba09198ee5ba2853e9a3a6661bf2885da16d2b9a79c275e8156ede8aa2aa6`.
`CONFIG_APP_REPRODUCIBLE_BUILD=y` removes build dates, times, and paths.

The script then uses that same container's esptool to patch the header for
16 MiB, DIO, 80 MHz and recalculate the appended image digest. The committed
21,744-byte canonical on-flash artifact has SHA-256:

```text
7aa50cc097763a47d00a7700df5b172c9b3df4c940fbf4984ab7496560c9c55e
```

The browser fingerprints this exact artifact, then uses its CRC-protected RTC
record to prove which validated app partition actually started. The application
sets the cleared custom word only after it finishes sending a complete status
response. The clear precedes publishing the selected partition, so a reset or
power loss between those writes leaves no stale positive proof. The canonical
ELF disassembly confirms its four zero stores precede the retained-record update
call. Firmware keeps the bootloader-owned range
`0x50001fe8..0x50002000` linker-reserved.

The artifact includes code from Espressif's ESP-IDF v5.5.1, distributed under
the Apache License 2.0; see [`LICENSE-ESP-IDF`](LICENSE-ESP-IDF). The pinned
upstream tree contains no top-level `NOTICE` file.

## Cable provisioning

Build the reader application, connect one reader by USB, and pass its explicit
serial port:

```sh
(cd firmware && cargo build --release)
./scripts/provision-reader.sh /dev/ttyACM1
```

This cable-only operation writes this canonical bootloader, generates and
writes the exact [`partitions.csv`](../partitions.csv), writes `app0`, and
erases `otadata` so `app0` is selected. It does not erase NVS, SPIFFS, or
coredump. Before writing, it requires the expected USB identity, unlocked
ESP32-C3 security state, 16 MiB flash, and an exact byte match between the
installed partition table and `partitions.csv`. The unlocked check
conservatively requires espflash's complete security flags word to be zero,
along with disabled Secure Boot and Flash Encryption. A corrupt, missing, or
other partition table is intentionally refused even for cable provisioning;
there is no force override because guessing data-partition boundaries risks
user data. Browser flashing only fingerprints the bootloader and partition
table; it never writes them or any data partition.
