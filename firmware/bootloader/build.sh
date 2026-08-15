#!/bin/sh
set -eu

image='espressif/idf@sha256:dfa2d076c796769c07c155eba6c672b9f395aec943b2ba3701b73379b5f9e884'
root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)

docker run --rm \
  -v "$root:/project" -w /project/firmware/bootloader "$image" \
  bash -lc 'patch --batch --forward --fuzz=0 -d "$IDF_PATH" -p1 \
    < /project/firmware/bootloader/record-loaded-partition.patch && \
    idf.py -D SDKCONFIG=/project/firmware/bootloader/sdkconfig \
    -B /project/firmware/bootloader/build \
    -D SDKCONFIG_DEFAULTS=/project/firmware/bootloader/sdkconfig.defaults \
    set-target esp32c3 bootloader && \
    python -m esptool --chip esp32c3 merge_bin --flash_mode dio \
    --flash_freq 80m --flash_size 16MB \
    -o /project/firmware/bootloader/ferris-bootloader.bin \
    0x0 /project/firmware/bootloader/build/bootloader/bootloader.bin && \
    chown -R "$(stat -c %u /project):$(stat -c %g /project)" \
      /project/firmware/bootloader/build \
      /project/firmware/bootloader/sdkconfig \
      /project/firmware/bootloader/ferris-bootloader.bin'

for required in \
  'CONFIG_APP_REPRODUCIBLE_BUILD=y' \
  'CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y' \
  'CONFIG_BOOTLOADER_CUSTOM_RESERVE_RTC=y' \
  'CONFIG_BOOTLOADER_CUSTOM_RESERVE_RTC_SIZE=0x4'; do
  grep -Fx "$required" "$root/firmware/bootloader/sdkconfig"
done
for forbidden in \
  CONFIG_BOOTLOADER_CUSTOM_RESERVE_RTC_IN_CRC \
  CONFIG_BOOTLOADER_SKIP_VALIDATE_IN_DEEP_SLEEP \
  CONFIG_BOOTLOADER_SKIP_VALIDATE_ON_POWER_ON \
  CONFIG_BOOTLOADER_SKIP_VALIDATE_ALWAYS; do
  grep -Fx "# $forbidden is not set" "$root/firmware/bootloader/sdkconfig"
done

printf '%s  %s\n' \
  '29ed19181687e75b56f5e676c556071e3eb38fafeae91e95d007e85873d18790' \
  "$root/firmware/bootloader/record-loaded-partition.patch" | sha256sum -c -
printf '%s  %s\n' \
  '974ba09198ee5ba2853e9a3a6661bf2885da16d2b9a79c275e8156ede8aa2aa6' \
  "$root/firmware/bootloader/build/bootloader/bootloader.bin" | sha256sum -c -
printf '%s  %s\n' \
  '7aa50cc097763a47d00a7700df5b172c9b3df4c940fbf4984ab7496560c9c55e' \
  "$root/firmware/bootloader/ferris-bootloader.bin" | sha256sum -c -
